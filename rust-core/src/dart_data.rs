//! Port of dart-data.cjs: OpenDART (금융감독원 전자공시) quarterly / annual sales, operating income, net income and EPS of Korean listed companies,
//! turned into the FMP income-statement shape and run through `fmp_financials::build_financials`. 0.2 s between requests, 12 h gz cache per code,
//! corp-code list cached 7 days. The key (safeStorage) and the calendar year (local time) come from JS with every call in `Ctx`.
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::PathBuf;
use std::sync::Mutex;

#[path = "fin_common.rs"]
mod fin;
use fin::*;

const BASE: &str = "https://opendart.fss.or.kr/api/";
/// 1분기 · 반기 · 3분기 · 사업보고서 and the end of the period they cover
const REPORTS: [(&str, &str); 4] = [("11013", "03-31"), ("11012", "06-30"), ("11014", "09-30"), ("11011", "12-31")];
const KEYS: [&str; 4] = ["revenue", "operatingIncome", "netIncome", "eps"];

pub struct Ctx {
    pub key: String,
    pub year: i64,
    pub msgs: Msgs,
}
impl Ctx {
    pub fn parse(json: &str) -> Ctx {
        let v: Value = serde_json::from_str(json).unwrap_or(Value::Null);
        Ctx {
            key: g(&v, "key").and_then(|k| k.as_str()).unwrap_or("").to_string(),
            year: g(&v, "year").and_then(|k| k.as_i64()).unwrap_or_else(|| civil_from_days(now_ms().div_euclid(86_400_000)).0),
            msgs: g(&v, "msgs").and_then(|m| serde_json::to_string(m).ok()).map(|s| msgs_from(&s)).unwrap_or_default(),
        }
    }
    fn m(&self, k: &str) -> String {
        m(&self.msgs, k)
    }
}

/// revenue / operatingIncome / netIncome / eps of one report: the 3-month figure (thstrm_amount) and year to date (thstrm_add_amount)
#[derive(Default, Clone)]
pub struct Vals {
    quarter: BTreeMap<&'static str, Option<f64>>,
    ytd: BTreeMap<&'static str, Option<f64>>,
}
fn amount(v: Option<&Value>) -> Option<f64> {
    if matches!(v, None | Some(Value::Null)) {
        return None;
    }
    let s = js_string(v).replace(',', "");
    let s = js_trim(&s);
    if s.is_empty() || s == "-" {
        return None;
    }
    let t = match s.strip_prefix('(').and_then(|r| r.strip_suffix(')')) {
        Some(inner) if !inner.contains('\n') => format!("-{inner}"),
        _ => s.to_string(),
    };
    Some(js_str_to_number(&t)).filter(|n| n.is_finite())
}
/// the account ids first, the Korean names (whitespace removed) as the fallback
fn ids_of(key: &str) -> [&'static str; 2] {
    match key {
        "revenue" => ["ifrs-full_Revenue", "ifrs_Revenue"],
        "operatingIncome" => ["dart_OperatingIncomeLoss", "ifrs-full_ProfitLossFromOperatingActivities"],
        "netIncome" => ["ifrs-full_ProfitLoss", "ifrs_ProfitLoss"],
        _ => ["ifrs-full_BasicEarningsLossPerShare", "ifrs_BasicEarningsLossPerShare"],
    }
}
fn name_matches(key: &str, nm: &str) -> bool {
    let base = nm.strip_suffix("(손실)").unwrap_or(nm);
    match key {
        "revenue" => ["매출액", "수익(매출액)", "영업수익", "매출"].contains(&nm),
        "operatingIncome" => ["영업이익", "영업이익(손실)", "영업손익"].contains(&nm),
        "netIncome" => ["당기순이익", "분기순이익", "반기순이익", "연결순이익", "연결분기순이익", "연결반기순이익", "연결당기순이익"].contains(&base),
        _ => base.strip_prefix("기본주당").map_or(false, |rest| ["이익", "순이익", "분기이익", "분기순이익", "반기이익", "반기순이익"].contains(&rest)),
    }
}
impl Vals {
    pub fn to_json(&self) -> Value {
        let mk = |m: &BTreeMap<&'static str, Option<f64>>| Value::Object(KEYS.iter().filter_map(|k| m.get(k).map(|v| (k.to_string(), nv(*v)))).collect());
        json!({"quarter": mk(&self.quarter), "ytd": mk(&self.ytd)})
    }
    pub fn from_json(v: &Value) -> Vals {
        let rd = |k: &str| -> BTreeMap<&'static str, Option<f64>> {
            KEYS.iter().filter_map(|key| gp(g(v, k), key).map(|x| (*key, num(Some(x))))).collect()
        };
        Vals { quarter: rd("quarter"), ytd: rd("ytd") }
    }
}
pub fn pick_json(list: &Value) -> Value {
    pick(list.as_array().map(|a| a.as_slice()).unwrap_or(&[])).to_json()
}
/// [{year, code, values}] -> {quarterly, annual}
pub fn rows_of_json(reports: &Value) -> Value {
    let list: Vec<(String, String, Vals)> = reports.as_array().map(|a| a.as_slice()).unwrap_or(&[]).iter().map(|r| (js_string(g(r, "year")), js_string(g(r, "code")), Vals::from_json(g(r, "values").unwrap_or(&Value::Null)))).collect();
    let (q, a) = rows_of(&list);
    json!({"quarterly": q, "annual": a})
}
pub fn msgs(json: &str) -> Msgs {
    msgs_from(json)
}
/// one statement list -> Vals
pub fn pick(list: &[Value]) -> Vals {
    let is: Vec<&Value> = list.iter().filter(|r| matches!(g(r, "sj_div").and_then(|s| s.as_str()), Some("IS") | Some("CIS"))).collect();
    let mut out = Vals::default();
    for key in KEYS {
        let ids = ids_of(key);
        let row = is.iter().find(|r| g(r, "account_id").and_then(|i| i.as_str()).map_or(false, |i| ids.contains(&i))).or_else(|| {
            is.iter().find(|r| {
                let nm: String = str_or_empty(g(r, "account_nm")).chars().filter(|c| !js_ws(*c)).collect();
                name_matches(key, &nm)
            })
        });
        let Some(row) = row else { continue };
        let q = amount(g(row, "thstrm_amount"));
        out.quarter.insert(key, q);
        out.ytd.insert(key, amount(g(row, "thstrm_add_amount")).or(q));
    }
    out
}

/// the corp code list is a zip with one xml file (CORPCODE.xml): read it through the zip's central directory
pub fn unzip_first(buf: &[u8], msgs: &Msgs) -> Result<Vec<u8>, String> {
    let bad = || m(msgs, "en103.main.dart.corpFile");
    let u32le = |o: usize| buf.get(o..o + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
    let u16le = |o: usize| buf.get(o..o + 2).map(|b| u16::from_le_bytes([b[0], b[1]]));
    let mut e = buf.len() as i64 - 22;
    while e >= 0 && u32le(e as usize) != Some(0x06054b50) {
        e -= 1;
    }
    if e < 0 {
        return Err(bad());
    }
    let cd = u32le(e as usize + 16).ok_or_else(bad)? as usize;
    if u32le(cd) != Some(0x02014b50) {
        return Err(bad());
    }
    let (method, size, local) = (u16le(cd + 10).ok_or_else(bad)?, u32le(cd + 20).ok_or_else(bad)? as usize, u32le(cd + 42).ok_or_else(bad)? as usize);
    let start = local + 30 + u16le(local + 26).ok_or_else(bad)? as usize + u16le(local + 28).ok_or_else(bad)? as usize;
    let data = buf.get(start.min(buf.len())..(start + size).min(buf.len())).unwrap_or(&[]);
    if method == 8 {
        let mut out = Vec::new();
        flate2::read::DeflateDecoder::new(data).read_to_end(&mut out).map_err(|e| e.to_string())?;
        Ok(out)
    } else {
        Ok(data.to_vec())
    }
}

/// `<k>\s*([^<]*?)\s*</k>` first match of a `<list>` body, '' when absent
fn tag_text(body: &str, k: &str) -> String {
    let open = format!("<{k}>");
    let close = format!("</{k}>");
    let mut from = 0;
    while let Some(p) = body[from..].find(&open) {
        let start = from + p + open.len();
        let text_end = body[start..].find('<').map_or(body.len(), |e| start + e);
        if body[text_end..].starts_with(&close) {
            return js_trim(&body[start..text_end]).to_string();
        }
        from = from + p + 1;
    }
    String::new()
}
/// stock code -> {corp, name}
pub fn parse_corp_codes(xml: &str) -> Map<String, Value> {
    let mut map = Map::new();
    let mut at = 0;
    while let Some(p) = xml[at..].find("<list>") {
        let s = at + p + 6;
        let Some(e) = xml[s..].find("</list>") else { break };
        let body = &xml[s..s + e];
        at = s + e + 7;
        let stock = tag_text(body, "stock_code");
        if stock.len() == 6 && stock.bytes().all(|b| b.is_ascii_digit()) {
            map.insert(stock, json!({"corp": tag_text(body, "corp_code"), "name": tag_text(body, "corp_name")}));
        }
    }
    map
}

fn opt(v: Option<f64>) -> Value {
    nv(v)
}
/// reports of (year, report code, values) -> quarterly and annual rows in the FMP income-statement shape
pub fn rows_of(reports: &[(String, String, Vals)]) -> (Vec<Value>, Vec<Value>) {
    let (mut quarterly, mut annual) = (Vec::new(), Vec::new());
    let mut years: Vec<&String> = reports.iter().map(|r| &r.0).collect();
    years.sort();
    years.dedup();
    for year in years {
        let of = |code: &str| reports.iter().find(|r| &r.0 == year && r.1 == code).map(|r| &r.2);
        let [q1, h1, q3, y] = [of("11013"), of("11012"), of("11014"), of("11011")];
        let row = |end: &str, v: &BTreeMap<&'static str, Option<f64>>| {
            let get = |k: &str| opt(v.get(k).copied().flatten());
            json!({"date": format!("{year}-{end}"), "revenue": get("revenue"), "operatingIncome": get("operatingIncome"), "netIncome": get("netIncome"), "eps": get("eps"), "reportedCurrency": "KRW"})
        };
        if let Some(v) = q1 { quarterly.push(row("03-31", &v.quarter)); }
        if let Some(v) = h1 { quarterly.push(row("06-30", &v.quarter)); }
        if let Some(v) = q3 { quarterly.push(row("09-30", &v.quarter)); }
        if let Some(y) = y {
            annual.push(row("12-31", &y.quarter));
            // the 4th quarter is not reported on its own: the year minus the first three quarters (year to date at 3분기)
            if let Some(q3) = q3 {
                let mut q4 = BTreeMap::new();
                for k in KEYS {
                    let a = y.quarter.get(k).copied().flatten();
                    let b = q3.ytd.get(k).copied().flatten();
                    q4.insert(k, match (a, b) { (Some(a), Some(b)) => Some(a - b), _ => None });
                }
                quarterly.push(row("12-31", &q4));
            }
        }
    }
    (quarterly, annual)
}

enum Resp {
    Json(Value),
    Bin(Vec<u8>),
}

pub struct DartData {
    dir: PathBuf,
    queue: Queue,
    meta: Mutex<Meta>,
    jobs: Jobs,
    codes: Mutex<Option<Map<String, Value>>>,
}

fn is_v1(v: &Value) -> bool {
    g(v, "version").and_then(|x| x.as_f64()) == Some(1.0)
}

impl DartData {
    pub fn new(root: &std::path::Path) -> Self {
        let dir = root.join("dart-data-v1");
        let _ = std::fs::create_dir_all(&dir);
        DartData { dir, queue: Queue::default(), meta: Mutex::new(Meta::default()), jobs: Jobs::default(), codes: Mutex::new(None) }
    }
    pub fn state(&self) -> Value {
        self.meta.lock().unwrap().json()
    }
    /// configure() / remove(): lastError cleared
    pub fn reset(&self) {
        self.meta.lock().unwrap().last_error.clear();
    }
    pub async fn idle(&self) {
        self.jobs.idle(Some(&self.queue)).await
    }

    fn safe_error(&self, e: &str, ctx: &Ctx) -> String {
        let mask = ctx.m("en103.main.dart.keyMask");
        let s = e.replace(if ctx.key.is_empty() { "__no_key__" } else { &ctx.key }, &mask);
        slice_utf16(&mask_param(&s, "crtfc_key", &format!("crtfc_key={mask}")), 240)
    }

    /// one request at a time, 0.2 s apart (OpenDART allows about 1,000 a minute and 20,000 a day per key)
    async fn request(&self, ctx: &Ctx, name: &str, params: &[(&str, String)], binary: bool) -> Result<Resp, String> {
        let mut next_at = self.queue.0.lock().await;
        if ctx.key.is_empty() {
            return Err(ctx.m("en103.main.dart.saveKey"));
        }
        sleep_until(*next_at).await;
        *next_at = now_ms() + 200;
        let mut q: Vec<(&str, String)> = vec![("crtfc_key", ctx.key.clone())];
        q.extend_from_slice(params);
        let url = format!("{BASE}{name}?{}", crate::http::query(&q));
        let result: Result<Resp, String> = async {
            let r = fetch(crate::http::Request::get(url).timeout(30000)).await?;
            if !r.ok() {
                return Err(format!("OpenDART HTTP {}", r.status));
            }
            if binary {
                if r.body.get(0..4) != Some(&[0x50, 0x4b, 0x03, 0x04]) {
                    let t = r.text();
                    let msg = t.find("<message>").map(|p| &t[p + 9..]).map(|s| s[..s.find('<').unwrap_or(s.len())].to_string()).filter(|s| !s.is_empty());
                    return Err(msg.unwrap_or_else(|| ctx.m("en103.main.dart.respFormat")));
                }
                return Ok(Resp::Bin(r.body));
            }
            let data = json_body(&r)?;
            let status = g(&data, "status").and_then(|s| s.as_str());
            if status != Some("000") && status != Some("013") {
                let message = if truthy(g(&data, "message")) { js_string(g(&data, "message")) } else { String::new() };
                return Err(format!("OpenDART {} {}", js_string(g(&data, "status")), message));
            }
            Ok(Resp::Json(data))
        }
        .await;
        let mut meta = self.meta.lock().unwrap();
        match result {
            Ok(r) => {
                meta.last_success = Some(now_ms());
                meta.last_error.clear();
                Ok(r)
            }
            Err(e) => {
                meta.last_error = self.safe_error(&e, ctx);
                Err(meta.last_error.clone())
            }
        }
    }
    async fn json(&self, ctx: &Ctx, name: &str, params: &[(&str, String)]) -> Result<Value, String> {
        match self.request(ctx, name, params, false).await? {
            Resp::Json(v) => Ok(v),
            Resp::Bin(_) => unreachable!(),
        }
    }

    /// 종목코드 -> (corp_code, name), kept for 7 days (the list is about 3 MB and changes rarely)
    async fn corp_code(&self, ctx: &Ctx, stock: &str) -> Result<(String, String), String> {
        let target = self.dir.join("corp-codes.json.gz");
        if self.codes.lock().unwrap().is_none() {
            if let Some(saved) = gz_read_json(&target) {
                if (now_ms() as f64 - js_to_number(g(&saved, "fetchedAt"))) < 7.0 * 86_400_000.0 {
                    if let Some(map) = g(&saved, "map").and_then(|m| m.as_object()) {
                        *self.codes.lock().unwrap() = Some(map.clone());
                    }
                }
            }
        }
        let known = self.codes.lock().unwrap().as_ref().map_or(false, |c| c.contains_key(stock));
        if !known {
            let Resp::Bin(zip) = self.request(ctx, "corpCode.xml", &[], true).await? else { unreachable!() };
            let xml = String::from_utf8_lossy(&unzip_first(&zip, &ctx.msgs)?).into_owned();
            let map = parse_corp_codes(&xml);
            let saved = json!({"fetchedAt": now_ms(), "map": Value::Object(map.clone())});
            *self.codes.lock().unwrap() = Some(map);
            gz_write_json(&target, &saved).map_err(|e| e.to_string())?;
        }
        let c = self.codes.lock().unwrap().as_ref().and_then(|c| c.get(stock).cloned());
        match c {
            Some(c) => Ok((str_or_empty(g(&c, "corp")), str_or_empty(g(&c, "name")))),
            None => Err(format!("{stock}{}", ctx.m("en103.main.dart.notListed"))),
        }
    }

    pub async fn get(&self, ctx: &Ctx, params: &Value) -> Result<Value, String> {
        let symbol = js_trim(&str_or_empty(g(params, "symbol"))).to_string();
        if symbol.len() != 6 || !symbol.bytes().all(|b| b.is_ascii_digit()) {
            return Err(ctx.m("en103.main.dart.codeCheck"));
        }
        let target = self.dir.join(format!("{symbol}.json.gz"));
        let saved = gz_read_json(&target);
        let out = |s: &Value, stale: bool, err: Option<&str>| {
            let mut extras = vec![("fetchedAt", g(s, "fetchedAt").cloned()), ("stale", Some(Value::Bool(stale)))];
            if let Some(e) = err {
                extras.push(("error", Some(sv(e))));
            }
            spread(g(s, "data"), extras)
        };
        if !truthy(g(params, "force")) {
            if let Some(s) = &saved {
                if is_v1(s) && (now_ms() as f64 - js_to_number(g(s, "fetchedAt"))) < 12.0 * 3_600_000.0 {
                    return Ok(out(s, false, None));
                }
            }
        }
        let job = async {
            let attempt: Result<Value, String> = async {
                let (corp, name) = self.corp_code(ctx, &symbol).await?;
                let mut reports: Vec<(String, String, Vals)> = Vec::new();
                // four years of reports: 13 quarters and the annual rows; consolidated (CFS) first, separate (OFS) when there is no consolidated
                for y in (ctx.year - 4)..=ctx.year {
                    for (code, _) in REPORTS {
                        let p = |div: &str| [("corp_code", corp.clone()), ("bsns_year", y.to_string()), ("reprt_code", code.to_string()), ("fs_div", div.to_string())];
                        let mut data = self.json(ctx, "fnlttSinglAcntAll.json", &p("CFS")).await?;
                        if g(&data, "status").and_then(|s| s.as_str()) == Some("013") {
                            data = self.json(ctx, "fnlttSinglAcntAll.json", &p("OFS")).await?;
                        }
                        if g(&data, "status").and_then(|s| s.as_str()) == Some("013") {
                            continue;
                        }
                        let Some(list) = g(&data, "list").and_then(|l| l.as_array()) else { continue };
                        reports.push((y.to_string(), code.to_string(), pick(list)));
                    }
                }
                if reports.is_empty() {
                    return Err(format!("{symbol}{}", ctx.m("en103.main.dart.noStatements")));
                }
                let (quarterly, annual) = rows_of(&reports);
                let input = json!({"symbol": symbol, "profile": [{"companyName": name, "currency": "KRW"}], "quarterly": quarterly, "annual": annual});
                let mut data = crate::fmp_financials::build_financials(&input, now_ms(), &ctx.m("en103.main.fmpFin.notice"));
                let o = data.as_object_mut().unwrap();
                o.insert("source".into(), sv("OpenDART"));
                o.insert("notice".into(), sv(&ctx.m("en103.main.dart.source")));
                o.insert("warnings".into(), json!([]));
                let fetched = now_ms();
                gz_write_json(&target, &json!({"version": 1, "fetchedAt": fetched, "data": data})).map_err(|e| e.to_string())?;
                Ok(spread(Some(&data), vec![("fetchedAt", Some(Value::from(fetched))), ("stale", Some(Value::Bool(false)))]))
            }
            .await;
            match attempt {
                Ok(v) => Ok(v),
                Err(e) => match &saved {
                    Some(s) if is_v1(s) => Ok(out(s, true, Some(&e))),
                    _ => Err(e),
                },
            }
        };
        self.jobs.run(&symbol, job).await
    }

    pub async fn probe(&self, ctx: &Ctx) -> Result<Value, String> {
        self.corp_code(ctx, "005930").await.map(|_| Value::Null)
    }
}
