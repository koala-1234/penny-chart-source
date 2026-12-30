//! Port of the data parts of financial-data.cjs: heatmap metadata from the saved financial files, ticker / bookmark logos (cached images in
//! `logo-cache-v1`) and the CoinGecko coin card. The IPC registration, the source choice of `financial:company` (it drives the fmp / sec / dart
//! services) and the Yahoo fund card (needs yahoo-auth.cjs) stay in the JS proxy.
use base64::Engine as _;
use serde_json::{json, Map, Value};
use std::io::Read;
use std::path::{Path, PathBuf};

#[path = "fin_common.rs"]
mod fin;
use fin::*;

const LOGO_TTL: f64 = 30.0 * 86_400_000.0;
const LOGO_MISS_TTL: f64 = 3.0 * 86_400_000.0;

fn ticker_ok(s: &str, allow_caret: bool) -> bool {
    pattern_ok(s, upper_digit, |c| upper_digit(c) || c == '.' || c == '-' || (allow_caret && c == '^'), 19)
}
/// `[...new Set(list)]`, then the limit and the pattern, else 'Invalid symbols'
fn symbol_list(v: Option<&Value>, max: usize) -> Result<Vec<String>, String> {
    let mut out: Vec<Value> = Vec::new();
    for x in v.and_then(|v| v.as_array()).map(|a| a.as_slice()).unwrap_or(&[]) {
        if !out.contains(x) {
            out.push(x.clone());
        }
    }
    if out.len() > max || out.iter().any(|s| !s.as_str().map_or(false, |s| ticker_ok(s, true))) {
        return Err("Invalid symbols".into());
    }
    Ok(out.into_iter().filter_map(|s| s.as_str().map(String::from)).collect())
}
fn age_ms(p: &Path) -> Option<f64> {
    let mt = std::fs::metadata(p).ok()?.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?;
    Some(now_ms() as f64 - mt.as_secs_f64() * 1000.0)
}
fn data_url(mime: &str, b: &[u8]) -> String {
    format!("data:{mime};base64,{}", base64::engine::general_purpose::STANDARD.encode(b))
}

/// heatmap metadata reads saved financial records only; never starts provider requests
pub fn compass_metadata(root: &Path, p: &Value) -> Result<Value, String> {
    let symbols = symbol_list(g(p, "symbols"), 2500)?;
    let mut out = Map::new();
    for symbol in symbols {
        let mut values: Map<String, Value> = Map::new();
        for file in [root.join("financial-data-v1").join(format!("{symbol}.json.gz")), root.join("fmp-data-v1").join(format!("{symbol}.profile.json.gz"))] {
            let Ok(raw) = std::fs::read(&file) else { continue };
            let mut buf = Vec::new();
            if flate2::read::MultiGzDecoder::new(&raw[..]).take(8 * 1024 * 1024 + 1).read_to_end(&mut buf).is_err() || buf.len() > 8 * 1024 * 1024 {
                continue;
            }
            let Ok(record) = serde_json::from_slice::<Value>(&buf) else { continue };
            if g(&record, "version").and_then(|v| v.as_f64()) != Some(1.0) {
                continue;
            }
            if let Some(vals) = gp(g(&record, "data"), "values").filter(|v| truthy(Some(v))).and_then(|v| v.as_object()) {
                for (k, v) in vals {
                    if !v.is_null() {
                        values.insert(k.clone(), v.clone());
                    }
                }
            }
        }
        let v = |k: &str| values.get(k);
        let mut o = Map::new();
        o.insert("name".into(), if truthy(v("companyName")) { v("companyName").unwrap().clone() } else { sv(&symbol) });
        o.insert("sector".into(), first_truthy(&[v("sector"), v("industry")]));
        o.insert("marketCap".into(), first_truthy(&[v("profileMarketCap"), v("marketCap")]));
        o.insert("shares".into(), first_truthy(&[v("shares")]));
        out.insert(symbol, Value::Object(o));
    }
    Ok(Value::Object(out))
}

/// public ticker images from FMP: png in `logo-cache-v1/<key>.png`, `.none` (empty file) when FMP answers 404; 30 days each
async fn compass_logo(dir: PathBuf, symbol: String) -> Option<String> {
    let key = symbol.replace(['.', '^'], "-");
    let (png, none) = (dir.join(format!("{key}.png")), dir.join(format!("{key}.none")));
    for (file, hit) in [(&png, true), (&none, false)] {
        if age_ms(file).map_or(false, |a| a < LOGO_TTL) {
            if !hit {
                return None;
            }
            if let Ok(b) = std::fs::read(&png) {
                return Some(data_url("image/png", &b));
            }
        }
    }
    let url = format!("https://financialmodelingprep.com/image-stock/{}.png", encode_uri_component(&key));
    if let Ok(r) = fetch(crate::http::Request::get(url).timeout(8000)).await {
        if r.ok() && r.header("content-type").map_or(false, |c| c.contains("image/png")) {
            if !r.body.is_empty() && r.body.len() < 200_000 {
                if write_replace(&png, &r.body).is_ok() {
                    return Some(data_url("image/png", &r.body));
                }
                return None;
            }
        }
        if r.status == 404 {
            let _ = std::fs::write(&none, b"");
        }
    }
    None
}
pub async fn compass_logos(root: PathBuf, p: &Value) -> Result<Value, String> {
    let symbols = symbol_list(g(p, "symbols"), 800)?;
    let dir = root.join("logo-cache-v1");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let mut out = Map::new();
    for batch in symbols.chunks(8) {
        let tasks: Vec<_> = batch.iter().map(|s| (s.clone(), tokio::spawn(compass_logo(dir.clone(), s.clone())))).collect();
        for (s, t) in tasks {
            if let Ok(Some(u)) = t.await {
                out.insert(s, Value::String(u));
            }
        }
    }
    Ok(Value::Object(out))
}

fn logo_mime(b: &[u8]) -> Option<&'static str> {
    if b.len() > 8 && b[..4] == [0x89, 0x50, 0x4e, 0x47] {
        Some("image/png")
    } else if b.len() > 3 && b[..3] == [0xff, 0xd8, 0xff] {
        Some("image/jpeg")
    } else if b.len() > 12 && &b[..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}
fn logo_urls(k: &str, s: &str) -> Vec<String> {
    if k == "crypto" {
        vec![format!("https://static.upbit.com/logos/{s}.png"), format!("https://bin.bnbstatic.com/static/assets/logos/{s}.png")]
    } else if s.starts_with(|c: char| c.is_ascii_digit()) {
        vec![format!("https://static.toss.im/png-icons/securities/icn-sec-fill-{s}.png")]
    } else {
        vec![format!("https://financialmodelingprep.com/image-stock/{}.png", s.replace('.', "-")), format!("https://static.toss.im/png-icons/securities/icn-sec-fill-{s}.png")]
    }
}
/// bookmark / search icons: coins from Upbit then Binance, stocks from Toss then FMP; sym2-<kind>-<symbol>.img (30 days) or .none (3 days).
/// Returns (id, Some(data url) | None for "no logo") or nothing when a network error left the question open.
async fn symbol_logo(dir: PathBuf, k: String, s: String) -> Option<(String, Value)> {
    let id = format!("{k}:{s}");
    let name = format!("sym2-{k}-{}", s.replace('.', "-"));
    let (img, none) = (dir.join(format!("{name}.img")), dir.join(format!("{name}.none")));
    if age_ms(&img).map_or(false, |a| a < LOGO_TTL) {
        if let Some(b) = std::fs::read(&img).ok() {
            if let Some(m) = logo_mime(&b) {
                return Some((id, Value::String(data_url(m, &b))));
            }
        }
    }
    if age_ms(&none).map_or(false, |a| a < LOGO_MISS_TTL) {
        return Some((id, Value::Null));
    }
    let urls = logo_urls(&k, &s);
    let mut missing = 0;
    for url in &urls {
        if let Ok(r) = fetch(crate::http::Request::get(url.clone()).timeout(8000)).await {
            if r.ok() {
                if let Some(m) = logo_mime(&r.body) {
                    if r.body.len() < 200 * 1024 {
                        if write_replace(&img, &r.body).is_ok() {
                            return Some((id, Value::String(data_url(m, &r.body))));
                        }
                        return None;
                    }
                }
                missing += 1;
            } else if r.status == 404 || r.status == 403 {
                missing += 1;
            }
        }
    }
    if missing == urls.len() {
        let _ = std::fs::write(&none, b"");
        return Some((id, Value::Null));
    }
    None
}
pub async fn symbol_logos(root: PathBuf, p: &Value) -> Result<Value, String> {
    let items: Vec<(String, String)> = g(p, "items")
        .and_then(|i| i.as_array())
        .map(|a| a.as_slice())
        .unwrap_or(&[])
        .iter()
        .filter_map(|x| {
            let k = g(x, "k").and_then(|k| k.as_str()).filter(|k| *k == "crypto" || *k == "stock")?;
            let s = g(x, "s").and_then(|s| s.as_str()).filter(|s| pattern_ok(s, upper_digit, |c| upper_digit(c) || c == '.' || c == '-', 19))?;
            Some((k.to_string(), s.to_string()))
        })
        .take(300)
        .collect();
    let dir = root.join("logo-cache-v1");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let mut out = Map::new();
    for batch in items.chunks(6) {
        let tasks: Vec<_> = batch.iter().map(|(k, s)| tokio::spawn(symbol_logo(dir.clone(), k.clone(), s.clone()))).collect();
        for t in tasks {
            if let Ok(Some((id, v))) = t.await {
                out.insert(id, v);
            }
        }
    }
    Ok(Value::Object(out))
}

// ---------------------------------------------------------------- CoinGecko coin card
async fn gecko_json(url: &str) -> Result<Value, String> {
    let r = fetch(crate::http::Request::get(url).header("Accept", "application/json").header("User-Agent", "PennyChart").timeout(15000)).await?;
    if r.status == 429 {
        return Err("CoinGecko: rate limited, try again in a minute".into());
    }
    if !r.ok() {
        return Err(format!("CoinGecko HTTP {}", r.status));
    }
    json_body(&r)
}
/// raw(v): Number.isFinite(v?.raw) ? v.raw : Number.isFinite(v) ? v : null
fn raw(v: Option<&Value>) -> Value {
    nv(num(gp(v, "raw")).or_else(|| num(v)))
}
fn plain(v: Option<&Value>) -> Value {
    let s = str_or_empty(v);
    let mut t = String::new();
    let mut at = 0;
    while let Some(p) = s[at..].find('<') {
        let start = at + p;
        let Some(e) = s[start..].find('>') else { break };
        t.push_str(&s[at..start]);
        at = start + e + 1;
    }
    t.push_str(&s[at..]);
    let t = js_trim(&t.replace("\r\n", "\n")).to_string();
    if t.is_empty() { Value::Null } else { Value::String(t) }
}
pub async fn gecko_coin(base: &str, hint: &str) -> Result<Value, String> {
    let code = base.to_uppercase();
    if code.is_empty() || code.chars().count() > 15 || !code.chars().all(upper_digit) {
        return Err("coin".into());
    }
    let search = gecko_json(&format!("https://api.coingecko.com/api/v3/search?query={}", encode_uri_component(&code))).await?;
    let found: Vec<&Value> = if truthy(g(&search, "coins")) { g(&search, "coins").and_then(|c| c.as_array()).map(|a| a.iter().collect()).unwrap_or_default() } else { Vec::new() };
    let same: Vec<&Value> = found.iter().copied().filter(|c| js_string(g(c, "symbol")).to_uppercase() == code).collect();
    let names: Vec<String> = hint.to_lowercase().split(['·', '/', ',']).map(|s| js_trim(s).to_string()).filter(|s| !s.is_empty()).collect();
    let by_name = same.iter().copied().find(|c| names.contains(&js_string(g(c, "name")).to_lowercase()));
    let ranked = same.iter().copied().filter(|c| num(g(c, "market_cap_rank")).is_some()).min_by(|a, b| num(g(a, "market_cap_rank")).partial_cmp(&num(g(b, "market_cap_rank"))).unwrap());
    let Some(pick) = by_name.or(ranked).or(same.first().copied()) else {
        return Ok(json!({"source": "CoinGecko", "matched": false, "symbol": code, "fetchedAt": now_ms()}));
    };
    let url = format!("https://api.coingecko.com/api/v3/coins/{}?localization=true&tickers=false&market_data=true&community_data=false&developer_data=false&sparkline=false", encode_uri_component(&str_or_empty(g(pick, "id"))));
    let j = gecko_json(&url).await?;
    let empty = Value::Object(Map::new());
    let m = g(&j, "market_data").filter(|m| truthy(Some(m))).unwrap_or(&empty);
    let usd = |k: &str| raw(gp(g(m, k), "usd"));
    let ko = gp(g(&j, "localization"), "ko");
    let name_ko = if truthy(ko) && ko != g(&j, "name") { ko.cloned().unwrap() } else { Value::Null };
    let categories: Vec<Value> = g(&j, "categories").and_then(|c| c.as_array()).map(|a| a.iter().filter(|c| truthy(Some(c))).take(6).cloned().collect()).unwrap_or_default();
    let homepage = g(&j, "links").and_then(|l| g(l, "homepage")).and_then(|h| h.as_array()).and_then(|a| a.iter().find(|h| truthy(Some(h)))).cloned().unwrap_or(Value::Null);
    let ath_date = gp(g(m, "ath_date"), "usd").filter(|d| truthy(Some(d))).map(|d| sv(&slice_utf16(&js_string(Some(d)), 10))).unwrap_or(Value::Null);
    let sym = if truthy(g(&j, "symbol")) { js_string(g(&j, "symbol")) } else { code.clone() };
    let mut o = Map::new();
    o.insert("source".into(), sv("CoinGecko"));
    o.insert("matched".into(), Value::Bool(true));
    o.insert("ambiguous".into(), Value::Bool(same.len() > 1 && by_name.is_none()));
    o.insert("id".into(), g(&j, "id").cloned().unwrap_or(Value::Null));
    o.insert("symbol".into(), sv(&sym.to_uppercase()));
    o.insert("name".into(), first_truthy(&[g(&j, "name")]));
    o.insert("nameKo".into(), name_ko);
    o.insert("rank".into(), nv(num(g(&j, "market_cap_rank"))));
    o.insert("descriptionKo".into(), plain(gp(g(&j, "description"), "ko")));
    o.insert("descriptionEn".into(), plain(gp(g(&j, "description"), "en")));
    o.insert("categories".into(), Value::Array(categories));
    o.insert("homepage".into(), homepage);
    o.insert("genesisDate".into(), first_truthy(&[g(&j, "genesis_date")]));
    o.insert("hashing".into(), first_truthy(&[g(&j, "hashing_algorithm")]));
    o.insert("marketCapUsd".into(), usd("market_cap"));
    o.insert("marketCapKrw".into(), raw(gp(g(m, "market_cap"), "krw")));
    o.insert("fdvUsd".into(), usd("fully_diluted_valuation"));
    o.insert("volumeUsd".into(), usd("total_volume"));
    o.insert("circulating".into(), raw(g(m, "circulating_supply")));
    o.insert("total".into(), raw(g(m, "total_supply")));
    o.insert("max".into(), raw(g(m, "max_supply")));
    o.insert("athUsd".into(), usd("ath"));
    o.insert("athDate".into(), ath_date);
    o.insert("fetchedAt".into(), Value::from(now_ms()));
    Ok(Value::Object(o))
}

/// `financial:company` cache (`financial-data-v1/<SYMBOL>.json.gz`): read / write like the .cjs (gzip of JSON.stringify, .tmp + rename).
/// Used by the stage-10 host glue (src-tauri/src/mods/financial_data.rs).
pub fn company_cache_read(p: &Path) -> Option<Value> {
    gz_read_json(p)
}
pub fn company_cache_write(p: &Path, v: &Value) -> std::io::Result<()> {
    gz_write_json(p, v)
}
