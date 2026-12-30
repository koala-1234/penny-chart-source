//! Port of fmp-financials.cjs: FMP statement rows -> the field set SEPA / the 판정 tab read (values, growth, margins, TTM).
//! Pure function. Same arithmetic order as the JS (left folds, `a/b*n`) so doubles come out identical; also the common builder of dart_data.
use serde_json::{Map, Value};

#[path = "fin_common.rs"]
mod fin;
use fin::*;

fn nullish(v: Option<&Value>) -> bool {
    matches!(v, None | Some(Value::Null))
}
fn ratio(a: Option<&Value>, b: Option<&Value>, n: f64) -> Value {
    match (num(a), num(b)) {
        (Some(a), Some(b)) if b != 0.0 => fval(a / b * n),
        _ => Value::Null,
    }
}
fn pct(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    match (a, b) {
        (Some(a), Some(b)) if b != 0.0 => Some((a - b) / b.abs() * 100.0),
        _ => None,
    }
}
fn dstr(r: Option<&Value>) -> Option<&str> {
    gp(r, "date").and_then(|d| d.as_str())
}
/// rows with a `YYYY-MM-DD` date, newest first (stable like Array#sort)
fn sorted(v: Option<&Value>) -> Vec<&Value> {
    let dated = |r: &&Value| dstr(Some(r)).map_or(false, |d| d.len() == 10 && d.bytes().enumerate().all(|(i, c)| if i == 4 || i == 7 { c == b'-' } else { c.is_ascii_digit() }));
    let mut rows: Vec<&Value> = v.and_then(|v| v.as_array()).map(|a| a.iter().filter(dated).collect()).unwrap_or_default();
    rows.sort_by(|a, b| dstr(Some(b)).cmp(&dstr(Some(a))));
    rows
}

/// `input`: {symbol, profile, quarterly, annual, balance, cashflow}; `notice`: the localized fmpFin.notice text.
pub fn build_financials(input: &Value, now: i64, notice: &str) -> Value {
    const DAY: f64 = 86_400_000.0;
    let arr = |k: &str| g(input, k);
    let empty = Value::Object(Map::new());
    let p = arr("profile").and_then(|a| a.as_array()).and_then(|a| a.first()).filter(|x| truthy(Some(x))).unwrap_or(&empty);
    let (q, y, bal, cash) = (sorted(arr("quarterly")), sorted(arr("annual")), sorted(arr("balance")), sorted(arr("cashflow")));
    let b = bal.first().copied().unwrap_or(&empty);
    let mut values = Map::new();
    let map = [("eps", "epsDiluted"), ("sales", "revenue"), ("income", "netIncome"), ("gross", "grossProfit"), ("operating", "operatingIncome")];
    // row[field] ?? (field === 'epsDiluted' ? row.eps : null)
    let get_num = |row: Option<&Value>, field: &str| -> Option<f64> {
        let r = gp(row, field);
        if nullish(r) && field == "epsDiluted" { num(gp(row, "eps")) } else { num(r) }
    };
    for (kind, rows, count) in [("Q", &q, 13usize), ("Y", &y, 6usize)] {
        for (name, field) in map {
            for i in 0..count {
                let row = rows.get(i).copied();
                let v = get_num(row, field);
                values.insert(format!("{name}{kind}{}", i + 1), nv(v));
                let prior = row.and_then(|row| {
                    let t = date_ms(dstr(Some(row)).unwrap_or(""));
                    rows.iter().copied().find(|r| (date_ms(dstr(Some(r)).unwrap_or("")) - t + 365.25 * DAY).abs() < 35.0 * DAY)
                });
                values.insert(format!("{name}{kind}Growth{}", i + 1), nv(pct(v, get_num(prior, field))));
            }
            for n in 2..=5usize {
                let a: Vec<Option<f64>> = (0..n).map(|i| num(values.get(&format!("{name}{kind}Growth{}", i + 1)))).collect();
                let all = a.iter().all(|x| x.is_some());
                let sum = a.iter().fold(0.0, |s, x| s + x.unwrap_or(0.0));
                values.insert(format!("{name}{kind}AvgGrowth{n}"), if all { fval(sum / n as f64) } else { Value::Null });
                values.insert(format!("{name}{kind}Acceleration{n}"), if all { Value::Bool(a.iter().enumerate().all(|(i, v)| i == n - 1 || v.unwrap() > a[i + 1].unwrap())) } else { Value::Null });
            }
        }
    }
    for (name, _) in map {
        let a: Vec<Option<f64>> = (0..4).map(|i| num(values.get(&format!("{name}Q{}", i + 1)))).collect();
        values.insert(format!("{name}TTM"), if a.iter().all(|x| x.is_some()) { fval(a.iter().fold(0.0, |s, x| s + x.unwrap())) } else { Value::Null });
    }
    let pk = |k: &str| g(p, k);
    let employees = {
        let raw = pk("fullTimeEmployees");
        let text = if nullish(raw) { String::new() } else { js_string(raw) };
        if !text.is_empty() && text.bytes().all(|c| c.is_ascii_digit()) { fval(js_str_to_number(&text)) } else { nv(num(raw)) }
    };
    let flag = |k: &str| pk(k).and_then(|v| v.as_bool());
    let security_type = if flag("isEtf") == Some(true) { sv("ETF") } else if flag("isFund") == Some(true) { sv("Fund") } else if flag("isAdr") == Some(true) { sv("ADR") }
        else if flag("isEtf") == Some(false) && flag("isFund") == Some(false) && flag("isAdr") == Some(false) { sv("Common Stock") } else { Value::Null };
    let market_cap = nv(if nullish(pk("marketCap")) { num(pk("mktCap")) } else { num(pk("marketCap")) });
    let bn = |k: &str| nv(num(g(b, k)));
    let mut put = |k: &str, v: Value| {
        values.insert(k.to_string(), v);
    };
    put("companyName", first_truthy(&[pk("companyName")]));
    put("ceo", first_truthy(&[pk("ceo")]));
    put("employees", employees);
    put("securityType", security_type);
    put("profileMarketCap", market_cap.clone());
    put("exchange", first_truthy(&[pk("exchangeShortName"), pk("exchange")]));
    put("website", first_truthy(&[pk("website")]));
    put("country", first_truthy(&[pk("country")]));
    put("sector", first_truthy(&[pk("sector")]));
    put("industry", first_truthy(&[pk("industry")]));
    put("cik", first_truthy(&[pk("cik")]));
    put("marketCap", market_cap);
    put("ipoDate", first_truthy(&[pk("ipoDate")]));
    put("beta", nv(num(pk("beta"))));
    put("assets", bn("totalAssets"));
    put("liabilities", bn("totalLiabilities"));
    put("equity", bn("totalStockholdersEquity"));
    put("cash", bn("cashAndCashEquivalents"));
    put("debtLong", bn("longTermDebt"));
    put("debtCurrent", bn("shortTermDebt"));
    put("currentAssets", bn("totalCurrentAssets"));
    put("currentLiabilities", bn("totalCurrentLiabilities"));
    put("shares", nv(num(gp(q.first().copied(), "weightedAverageShsOutDil"))));
    let r = |values: &Map<String, Value>, a: &str, bk: &str, n: f64| ratio(values.get(a), values.get(bk), n);
    let v = r(&values, "currentAssets", "currentLiabilities", 1.0);
    values.insert("currentRatio".into(), v);
    let v = ratio(g(b, "totalDebt"), values.get("equity"), 1.0);
    values.insert("debtEquity".into(), v);
    for (k, a, bk) in [("netMargin", "incomeTTM", "salesTTM"), ("grossMargin", "grossTTM", "salesTTM"), ("operatingMargin", "operatingTTM", "salesTTM"), ("returnOnEquity", "incomeTTM", "equity"), ("returnOnAssets", "incomeTTM", "assets")] {
        let v = r(&values, a, bk, 100.0);
        values.insert(k.into(), v);
    }
    let cf: Vec<&Value> = cash.iter().take(4).copied().collect();
    let fcf = if cf.len() == 4 && cf.iter().all(|r| num(g(r, "freeCashFlow")).is_some()) { fval(cf.iter().fold(0.0, |s, r| s + num(g(r, "freeCashFlow")).unwrap())) } else { Value::Null };
    values.insert("freeCashflowTTM".into(), fcf);
    // 4.1.0: inputs of the valuation ratios (renderer/valuation.mjs). Every sum needs all of its quarters, otherwise null.
    let sum4 = |rows: &[&Value], from: usize, field: &str| -> Option<f64> {
        let a: Vec<Option<f64>> = (from..from + 4).map(|i| num(gp(rows.get(i).copied(), field))).collect();
        if a.iter().all(|x| x.is_some()) { Some(a.iter().fold(0.0, |s, x| s + x.unwrap())) } else { None }
    };
    let da = sum4(&q, 0, "depreciationAndAmortization");
    let ebitda = match (sum4(&q, 0, "operatingIncome"), da) { (Some(a), Some(b)) => Some(a + b), _ => None };
    let year_ago = bal.iter().copied().find(|r| (date_ms(dstr(Some(r)).unwrap_or("")) - date_ms(dstr(bal.first().copied()).unwrap_or("")) + 365.25 * DAY).abs() < 35.0 * DAY);
    for (k, v) in [
        ("daTTM", da),
        ("ebitdaTTM", ebitda),
        ("taxTTM", sum4(&q, 0, "incomeTaxExpense")),
        ("pretaxTTM", sum4(&q, 0, "incomeBeforeTax")),
        ("cashflowTTM", sum4(&cash, 0, "operatingCashFlow")),
        ("retainedEarnings", num(g(b, "retainedEarnings"))),
        ("incomePriorTTM", sum4(&q, 4, "netIncome")),
        ("salesPriorTTM", sum4(&q, 4, "revenue")),
        ("grossPriorTTM", sum4(&q, 4, "grossProfit")),
        ("assetsPrior", num(gp(year_ago, "totalAssets"))),
        ("currentAssetsPrior", num(gp(year_ago, "totalCurrentAssets"))),
        ("currentLiabilitiesPrior", num(gp(year_ago, "totalCurrentLiabilities"))),
        ("debtLongPrior", num(gp(year_ago, "longTermDebt"))),
        ("sharesPrior", num(gp(q.get(4).copied(), "weightedAverageShsOutDil"))),
    ] {
        values.insert(k.into(), nv(v));
    }
    for (kind, rows) in [("Q", &q), ("Y", &y)] {
        for (i, row) in rows.iter().enumerate() {
            for (field, raw) in [("grossMargin", "grossProfit"), ("operatingMargin", "operatingIncome"), ("netMargin", "netIncome")] {
                values.insert(format!("{field}{kind}{}", i + 1), ratio(g(row, raw), g(row, "revenue"), 100.0));
            }
        }
    }
    let first_date = |rows: &Vec<&Value>| first_truthy(&[gp(rows.first().copied(), "date")]);
    let currency = first_truthy(&[gp(q.first().copied(), "reportedCurrency"), gp(y.first().copied(), "reportedCurrency"), pk("currency")]);
    let mut out = Map::new();
    out.insert("source".into(), sv("FMP"));
    if let Some(s) = arr("symbol") {
        out.insert("symbol".into(), s.clone());
    }
    out.insert("currency".into(), currency);
    out.insert("asOf".into(), sv(&ymd(now)));
    out.insert("qEnd".into(), first_date(&q));
    out.insert("yEnd".into(), first_date(&y));
    out.insert("values".into(), Value::Object(values));
    out.insert("quarterEnds".into(), Value::Array(q.iter().take(13).map(|r| g(r, "date").cloned().unwrap_or(Value::Null)).collect()));
    let mut periods = Map::new();
    periods.insert("quarterly".into(), first_date(&q));
    periods.insert("annual".into(), first_date(&y));
    out.insert("periods".into(), Value::Object(periods));
    out.insert("notice".into(), sv(notice));
    Value::Object(out)
}
