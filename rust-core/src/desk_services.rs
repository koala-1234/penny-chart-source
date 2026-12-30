//! Port of the macro-series half of desk-services.cjs: NY Fed reference rates (EFFR / SOFR / OBFR) and US Treasury daily yield
//! curves, kept on disk as macro-<id>.json (full history, later refreshes fetch only the recent tail).
//! OrderService and validateOrder stay in JS (Electron dialog, injected callbacks, shared by ai-trading / lan-sync; no network
//! or parsing cost). Titles of the series are the ones the JS module computed at load (the proxy hands them over).
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{OnceLock, RwLock};

#[path = "mkt_util.rs"]
mod util;
#[path = "prefs_jsjson.rs"]
mod jsjson;
pub use util::JsErr;
use util::{day_of, now_ms, Flight, Strings};

static STR: Strings = Strings::new();
static TITLES: RwLock<Option<HashMap<String, String>>> = RwLock::new(None);

/// {id: title} as the JS module built it at load
pub fn set_titles(json: &str) {
    if let Ok(m) = serde_json::from_str::<HashMap<String, String>>(json) {
        *TITLES.write().unwrap() = Some(m);
    }
}
pub fn set_strings(json: &str) {
    STR.set(json);
}

const NYFED: [(&str, &str, &str); 3] = [("EFFR", "unsecured/effr", "2000-07-03"), ("SOFR", "secured/sofr", "2018-04-02"), ("OBFR", "unsecured/obfr", "2016-03-01")];
const TREASURY: [(&str, &str); 9] =
    [("US1M", "1 Mo"), ("US3M", "3 Mo"), ("US6M", "6 Mo"), ("US1Y", "1 Yr"), ("US2Y", "2 Yr"), ("US5Y", "5 Yr"), ("US10Y", "10 Yr"), ("US20Y", "20 Yr"), ("US30Y", "30 Yr")];

fn is_nyfed(id: &str) -> bool {
    NYFED.iter().any(|n| n.0 == id)
}
fn is_series(id: &str) -> bool {
    is_nyfed(id) || TREASURY.iter().any(|t| t.0 == id) || id == "US10Y2Y"
}
/// Object.keys(SERIES): NY Fed ids, Treasury ids, then the 10-2 curve
fn macro_ids() -> Vec<&'static str> {
    NYFED.iter().map(|n| n.0).chain(TREASURY.iter().map(|t| t.0)).chain(["US10Y2Y"]).collect()
}
fn title(id: &str) -> String {
    TITLES.read().unwrap().as_ref().and_then(|m| m.get(id)).cloned().unwrap_or_default()
}

fn get<'a>(v: &'a Value, k: &str) -> Option<&'a Value> {
    jsjson::get(v, k)
}
fn read_macro(dir: &Path, id: &str) -> Option<Value> {
    jsjson::read_json(&dir.join(format!("macro-{id}.json")))
}
fn is_full(v: &Option<Value>) -> bool {
    v.as_ref().and_then(|o| get(o, "full")).map_or(false, |f| jsjson::truthy(Some(f)))
}
fn points_of(v: &Value) -> Vec<Value> {
    get(v, "points").and_then(|p| p.as_array()).cloned().unwrap_or_default()
}

fn write_macro(dir: &Path, id: &str, old: &Option<Value>, points: Vec<Value>, source: &str, url: &str) -> Result<Value, JsErr> {
    // Map by date: a new point replaces the old one in place, new dates go last; then a stable sort by time
    let mut order: Vec<String> = vec![];
    let mut by: HashMap<String, Value> = HashMap::new();
    let key = |p: &Value| get(p, "date").map(util::stringify).unwrap_or_else(|| "undefined".into());
    let existing = if is_full(old) { points_of(old.as_ref().unwrap()) } else { vec![] };
    for p in existing.into_iter().chain(points) {
        let k = key(&p);
        if by.insert(k.clone(), p).is_none() {
            order.push(k);
        }
    }
    let mut all: Vec<Value> = order.iter().map(|k| by[k].clone()).collect();
    all.sort_by(|a, b| jsjson::to_number(get(a, "time")).partial_cmp(&jsjson::to_number(get(b, "time"))).unwrap_or(std::cmp::Ordering::Equal));
    let result = json!({"id": id, "title": title(id), "points": all, "source": source, "url": url, "fetchedAt": jsjson::num(now_ms()), "full": true, "stale": false});
    let file = dir.join(format!("macro-{id}.json"));
    let tmp = dir.join(format!("macro-{id}.json.tmp"));
    std::fs::write(&tmp, util::stringify(&result)).map_err(|e| JsErr::new(e.to_string()))?;
    std::fs::rename(&tmp, &file).map_err(|e| JsErr::new(e.to_string()))?;
    Ok(result)
}

async fn http_get(url: &str, json: bool) -> Result<Value, JsErr> {
    let r = crate::http::send(crate::http::Request::get(url).header("user-agent", "Mozilla/5.0 OpenAlgo-Desktop").timeout(30000)).await?;
    if !r.ok() {
        return Err(JsErr::new(format!("{}{}", STR.l("ui.8a47e21f455b"), r.status)));
    }
    if json {
        Ok(r.json()?)
    } else {
        Ok(Value::String(r.text()))
    }
}

fn point(date: &str, value: f64) -> Value {
    json!({"time": jsjson::num(util::parse_date(&format!("{date}T00:00:00Z")) / 1000.0), "value": jsjson::num(value), "date": date})
}

async fn refresh_nyfed(id: &str, dir: &Path) -> Result<(), JsErr> {
    let (_, route, start) = *NYFED.iter().find(|n| n.0 == id).unwrap();
    let old = read_macro(dir, id);
    let last = if is_full(&old) { points_of(old.as_ref().unwrap()).pop() } else { None };
    let from = match last {
        Some(p) => get(&p, "date").map(jsjson::to_js_string).unwrap_or_else(|| "undefined".into()),
        None => start.to_string(),
    };
    let url = format!("https://markets.newyorkfed.org/api/rates/{route}/search.json?startDate={from}&endDate={}", day_of(now_ms())?);
    let j = http_get(&url, true).await?;
    // json.refRates || []: a JSON null answer is the TypeError the JS throws
    let rates = match &j {
        Value::Null => return Err(JsErr::new("Cannot read properties of null (reading 'refRates')")),
        v => match get(v, "refRates") {
            Some(Value::Array(a)) => a.clone(),
            r if !jsjson::truthy(r) => vec![],
            _ => return Err(JsErr::new("(json.refRates || []).filter is not a function")),
        },
    };
    let points: Vec<Value> = rates
        .iter()
        .filter(|r| jsjson::is_str(get(r, "type"), id) && matches!(get(r, "percentRate"), Some(Value::Number(n)) if n.as_f64().map_or(false, f64::is_finite)))
        .map(|r| {
            let date = get(r, "effectiveDate").map(jsjson::to_js_string).unwrap_or_else(|| "undefined".into());
            json!({"time": jsjson::num(util::parse_date(&format!("{date}T00:00:00Z")) / 1000.0), "value": get(r, "percentRate").cloned(), "date": get(r, "effectiveDate").cloned()})
        })
        .collect();
    if points.is_empty() && !is_full(&old) {
        return Err(JsErr::new(STR.l("ui.7f9579922194")));
    }
    write_macro(dir, id, &old, points, &STR.l("ui.1652e76386b5"), &url)?;
    Ok(())
}

/// (12.345).toFixed(2) of ECMAScript: the exact decimal value rounded half up (Rust rounds ties to even)
fn to_fixed2(x: f64) -> f64 {
    if !x.is_finite() {
        return x;
    }
    let exact = format!("{:.30}", x.abs());
    let (int, frac) = exact.split_once('.').unwrap();
    let mut n: u128 = format!("{}{}", int, &frac[..2]).parse().unwrap_or(0);
    if frac.as_bytes()[2] >= b'5' {
        n += 1;
    }
    let v = n as f64 / 100.0;
    if x < 0.0 { -v } else { v }
}

struct Row {
    date: String,
    values: HashMap<String, f64>,
}

async fn refresh_treasury(dir: &Path) -> Result<(), JsErr> {
    let old = read_macro(dir, "US10Y");
    let (year, month, ..) = util::ymd_dow(now_ms());
    let years: Vec<i64> = if is_full(&old) {
        if month == 1 { vec![year, year - 1] } else { vec![year] }
    } else {
        (1990..=year).collect()
    };
    let mut rows: Vec<Row> = vec![];
    for y in years {
        let url = format!("https://home.treasury.gov/resource-center/data-chart-center/interest-rates/daily-treasury-rates.csv/{y}/all?type=daily_treasury_yield_curve&field_tdr_date_value={y}&page&_format=csv");
        let text = match http_get(&url, false).await? {
            Value::String(s) => s,
            _ => String::new(),
        };
        let trimmed = jsjson::trim(&text);
        let mut lines = trimmed.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l));
        let head: Vec<String> = lines.next().unwrap_or("").split(',').map(|s| jsjson::trim(&s.replace('"', "")).to_string()).collect();
        for line in lines {
            let cells: Vec<&str> = line.split(',').collect();
            let mut d = cells[0].split('/');
            let (m, dd, yy) = (d.next().unwrap_or(""), d.next().unwrap_or("undefined"), d.next().unwrap_or("undefined"));
            let mut values = HashMap::new();
            for (i, h) in head.iter().enumerate() {
                let v = match cells.get(i) {
                    None => f64::NAN,
                    Some(c) if jsjson::trim(c).is_empty() => f64::NAN,
                    Some(c) => jsjson::to_number(Some(&Value::String((*c).to_string()))),
                };
                values.insert(h.clone(), v);
            }
            rows.push(Row { date: format!("{yy}-{m}-{dd}"), values });
        }
    }
    let source = STR.l("ui.6d5e3d704fb9");
    let url = "https://home.treasury.gov/resource-center/data-chart-center/interest-rates/TextView?type=daily_treasury_yield_curve";
    let fin = |r: &Row, c: &str| r.values.get(c).copied().filter(|v| v.is_finite());
    for (id, col) in TREASURY {
        let pts: Vec<Value> = rows.iter().filter_map(|r| fin(r, col).map(|v| point(&r.date, v))).collect();
        write_macro(dir, id, &read_macro(dir, id), pts, &source, url)?;
    }
    let pts: Vec<Value> = rows.iter().filter_map(|r| Some(point(&r.date, to_fixed2(fin(r, "10 Yr")? - fin(r, "2 Yr")?)))).collect();
    write_macro(dir, "US10Y2Y", &read_macro(dir, "US10Y2Y"), pts, &source, url)?;
    Ok(())
}

fn flight() -> &'static Flight<Result<(), JsErr>> {
    static F: OnceLock<Flight<Result<(), JsErr>>> = OnceLock::new();
    F.get_or_init(Flight::new)
}

async fn refresh_macro(id: &str, dir: &Path) -> Result<Option<Value>, JsErr> {
    let treasury = !is_nyfed(id);
    let key = if treasury { "treasury".to_string() } else { id.to_string() };
    let (idc, d) = (id.to_string(), dir.to_path_buf());
    flight()
        .run(&key, async move {
            if treasury {
                refresh_treasury(&d).await
            } else {
                refresh_nyfed(&idc, &d).await
            }
        })
        .await?;
    Ok(read_macro(dir, id))
}

/// Panel view: the recent part of the stored history (refreshed when older than an hour).
pub async fn macro_series(id: &str, dir: &Path, limit: f64, force: bool) -> Result<Value, JsErr> {
    if !is_series(id) {
        return Err(JsErr::new(STR.l("ui.5e035f9b0fe6")));
    }
    let mut data = read_macro(dir, id);
    let old_by_age = now_ms() - jsjson::to_number(data.as_ref().and_then(|d| get(d, "fetchedAt"))) > 3_600_000.0;
    if force || !is_full(&data) || old_by_age {
        match refresh_macro(id, dir).await {
            Ok(d) => data = d,
            Err(e) => match data.take() {
                None => return Err(e),
                Some(Value::Object(mut m)) => {
                    m.insert("stale".into(), json!(true));
                    m.insert("error".into(), json!(e.message));
                    data = Some(Value::Object(m));
                }
                Some(other) => data = Some(other),
            },
        }
    }
    let Some(Value::Object(mut m)) = data else { return Err(JsErr::new("Cannot read properties of null (reading 'points')")) };
    let pts = m.get("points").and_then(|p| p.as_array()).cloned().unwrap_or_default();
    // points.slice(-limit)
    let n = if limit.is_nan() { 0.0 } else { limit.trunc() };
    let len = pts.len() as f64;
    let from = if -n < 0.0 { (len - n).max(0.0) } else { (-n).min(len) } as usize;
    m.insert("total".into(), json!(pts.len()));
    m.insert("points".into(), Value::Array(pts[from..].to_vec()));
    Ok(Value::Object(m))
}

/// Download/refresh every macro series' full history (the history download "macro" option).
pub async fn download_macro_history(dir: &Path) -> Value {
    let mut failed: Vec<Value> = vec![];
    for id in ["US10Y", "EFFR", "SOFR", "OBFR"] {
        if let Err(e) = refresh_macro(id, dir).await {
            failed.push(json!(format!("{id}: {}", e.message)));
        }
    }
    let series: Vec<Value> = macro_ids()
        .into_iter()
        .filter(|id| is_full(&read_macro(dir, id)))
        .map(|id| json!({"id": id, "title": title(id), "points": points_of(&read_macro(dir, id).unwrap()).len()}))
        .collect();
    json!({"series": series, "failed": failed, "at": jsjson::num(now_ms())})
}

pub fn text(v: &Value) -> String {
    util::stringify(v)
}
