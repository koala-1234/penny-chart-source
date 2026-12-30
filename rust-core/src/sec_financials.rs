//! Port of sec-financials.cjs: SEC companyfacts + submissions -> the same field set as the FMP builder (values, growth, margins, TTM).
//! Pure function. Tie-breaks of the JS sorts (stable, first minimum wins) are kept, because the picked filing decides the number.
use serde_json::{Map, Value};
use std::collections::HashMap;

#[path = "fin_common.rs"]
mod fin;
use fin::*;

const DAY: f64 = 86_400_000.0;
const FORMS: [&str; 9] = ["10-Q", "10-Q/A", "10-K", "10-K/A", "20-F", "20-F/A", "40-F", "40-F/A", "6-K"];
#[derive(Clone, Copy, PartialEq)]
enum Unit {
    Eps,
    Shares,
    Currency,
}
const TAGS: [(&str, &[&str]); 18] = [
    ("eps", &["EarningsPerShareDiluted", "EarningsPerShareBasic"]),
    ("sales", &["RevenueFromContractWithCustomerExcludingAssessedTax", "RevenueFromContractWithCustomerIncludingAssessedTax", "Revenues", "SalesRevenueNet", "Revenue"]),
    ("income", &["NetIncomeLoss", "ProfitLoss"]),
    ("gross", &["GrossProfit"]),
    ("operating", &["OperatingIncomeLoss"]),
    ("cashflow", &["NetCashProvidedByUsedInOperatingActivities"]),
    ("capex", &["PaymentsToAcquirePropertyPlantAndEquipment"]),
    ("assets", &["Assets"]),
    ("liabilities", &["Liabilities"]),
    ("equity", &["StockholdersEquity", "StockholdersEquityIncludingPortionAttributableToNoncontrollingInterest", "Equity"]),
    ("currentAssets", &["AssetsCurrent"]),
    ("currentLiabilities", &["LiabilitiesCurrent"]),
    ("cash", &["CashAndCashEquivalentsAtCarryingValue", "CashCashEquivalentsAndShortTermInvestments"]),
    ("debtCurrent", &["LongTermDebtCurrent", "LongTermDebtAndCapitalLeaseObligationsCurrent"]),
    ("debtLong", &["LongTermDebtNoncurrent", "LongTermDebt"]),
    ("shares", &["EntityCommonStockSharesOutstanding", "CommonStockSharesOutstanding"]),
    ("publicFloatValue", &["EntityPublicFloat"]),
    ("retainedEarnings", &["RetainedEarningsAccumulatedDeficit"]),
];

#[derive(Clone)]
struct Rec {
    start: Option<String>,
    end: String,
    val: f64,
    filed: String,
    tag: String,
    unit: &'static str,
    priority: usize,
}

fn days(a: &str, b: &str) -> f64 {
    (date_ms(b) - date_ms(a)) / DAY + 1.0
}
fn pct(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    match (a, b) {
        (Some(a), Some(b)) if b != 0.0 => Some((a - b) / b.abs() * 100.0),
        _ => None,
    }
}
fn ratio(a: Option<f64>, b: Option<f64>, scale: f64) -> Option<f64> {
    match (a, b) {
        (Some(a), Some(b)) if b != 0.0 => Some(a / b * scale),
        _ => None,
    }
}
fn mean(a: &[Option<f64>]) -> Option<f64> {
    if a.is_empty() || a.iter().any(|x| x.is_none()) { None } else { Some(a.iter().fold(0.0, |s, v| s + v.unwrap()) / a.len() as f64) }
}

fn records(facts: &Value, names: &[&str], unit: Unit, as_of: &str) -> Vec<Rec> {
    let mut out = Vec::new();
    for (priority, tag) in names.iter().enumerate() {
        for ns in ["us-gaap", "ifrs-full", "dei"] {
            let Some(field) = gp(gp(g(facts, "facts"), ns), tag).filter(|f| truthy(Some(f))) else { continue };
            let units = gp(Some(field), "units");
            let chosen: &'static str = match unit {
                Unit::Currency => {
                    if units.and_then(|u| u.as_object()).map_or(false, |u| u.contains_key("USD")) { "USD" } else { continue }
                }
                Unit::Eps => "USD/shares",
                Unit::Shares => "shares",
            };
            let Some(list) = gp(units, chosen).and_then(|l| l.as_array()) else { continue };
            for r in list {
                let (Some(val), Some(end), Some(filed)) = (num(g(r, "val")), g(r, "end").and_then(|e| e.as_str()), g(r, "filed").and_then(|e| e.as_str())) else { continue };
                if !date_ms(end).is_finite() || filed.is_empty() || filed > as_of || end > as_of {
                    continue;
                }
                if !g(r, "form").and_then(|f| f.as_str()).map_or(false, |f| FORMS.contains(&f)) {
                    continue;
                }
                out.push(Rec { start: g(r, "start").and_then(|s| s.as_str()).map(String::from), end: end.to_string(), val, filed: filed.to_string(), tag: tag.to_string(), unit: chosen, priority });
            }
        }
    }
    out
}

/// Map keyed `start|end`: the better record replaces the old one but keeps its place (priority first, then the later filing)
fn unique(rows: Vec<Rec>) -> Vec<Rec> {
    let mut idx: HashMap<String, usize> = HashMap::new();
    let mut out: Vec<Rec> = Vec::new();
    for r in rows {
        let key = format!("{}|{}", r.start.as_deref().unwrap_or(""), r.end);
        match idx.get(&key) {
            None => {
                idx.insert(key, out.len());
                out.push(r);
            }
            Some(&i) => {
                let old = &out[i];
                if r.priority < old.priority || (r.priority == old.priority && r.filed > old.filed) {
                    out[i] = r;
                }
            }
        }
    }
    out
}

fn durations(rows: &[Rec], quarter: bool, additive: bool) -> Vec<Rec> {
    let valid = unique(rows.iter().filter(|r| r.start.as_deref().map_or(false, |s| date_ms(s).is_finite())).cloned().collect());
    let len = |r: &Rec| days(r.start.as_deref().unwrap(), &r.end);
    if !quarter {
        let mut v: Vec<Rec> = valid.into_iter().filter(|r| (330.0..=400.0).contains(&len(r))).collect();
        v.sort_by(|a, b| b.end.cmp(&a.end));
        return v;
    }
    let mut result: Vec<Rec> = valid.iter().filter(|r| (65.0..=115.0).contains(&len(r))).cloned().collect();
    if additive {
        for r in &valid {
            let l = len(r);
            if l < 145.0 || l > 400.0 {
                continue;
            }
            let earlier = valid
                .iter()
                .filter(|p| p.tag == r.tag && p.unit == r.unit && p.start == r.start && p.end < r.end && (65.0..=115.0).contains(&days(&p.end, &r.end)))
                .min_by(|a, b| b.end.cmp(&a.end).then(b.filed.cmp(&a.filed)));
            let Some(earlier) = earlier else { continue };
            let start = ymd((date_ms(&earlier.end) + DAY) as i64);
            if !result.iter().any(|q| q.end == r.end && q.tag == r.tag) {
                let mut d = r.clone();
                d.start = Some(start);
                d.val = r.val - earlier.val;
                d.filed = if r.filed > earlier.filed { r.filed.clone() } else { earlier.filed.clone() };
                result.push(d);
            }
        }
    }
    let mut v = unique(result);
    v.sort_by(|a, b| b.end.cmp(&a.end));
    v
}

fn days_in_month(y: i64, m: i64) -> i64 {
    days_from_civil(if m == 12 { y + 1 } else { y }, if m == 12 { 1 } else { m + 1 }, 1) - days_from_civil(y, m, 1)
}
fn shifted(end: &str, months: i64) -> String {
    let (y, m, d) = civil_from_days((date_ms(end) / DAY).floor() as i64);
    let total = y * 12 + (m - 1) - months;
    let (ny, nm) = (total.div_euclid(12), total.rem_euclid(12) + 1);
    ymd(days_from_civil(ny, nm, d.min(days_in_month(ny, nm))) * 86_400_000)
}
fn at<'a>(series: &'a [Rec], end: Option<&str>) -> Option<&'a Rec> {
    let end = end.filter(|e| !e.is_empty())?;
    let t = date_ms(end);
    series
        .iter()
        .filter(|r| (date_ms(&r.end) - t).abs() <= 20.0 * DAY)
        .min_by(|a, b| {
            let (da, db) = ((date_ms(&a.end) - t).abs(), (date_ms(&b.end) - t).abs());
            da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal).then(b.filed.cmp(&a.filed)).then(a.priority.cmp(&b.priority))
        })
}
fn latest(rows: &[Rec]) -> Option<Rec> {
    let v = unique(rows.iter().filter(|r| r.start.as_deref().map_or(true, |s| s.is_empty())).cloned().collect());
    v.into_iter().min_by(|a, b| b.end.cmp(&a.end).then(b.filed.cmp(&a.filed)).then(a.priority.cmp(&b.priority)))
}
fn sic_sector(code: Option<&Value>) -> Value {
    let n = js_to_number(code);
    let name = if (100.0..1000.0).contains(&n) { "Agriculture" }
        else if (1000.0..1500.0).contains(&n) { "Mining" }
        else if (1500.0..1800.0).contains(&n) { "Construction" }
        else if (2000.0..4000.0).contains(&n) { "Manufacturing" }
        else if (4000.0..5000.0).contains(&n) { "Transportation & Utilities" }
        else if (5000.0..5200.0).contains(&n) { "Wholesale Trade" }
        else if (5200.0..6000.0).contains(&n) { "Retail Trade" }
        else if (6000.0..6800.0).contains(&n) { "Finance, Insurance & Real Estate" }
        else if (7000.0..9000.0).contains(&n) { "Services" }
        else if (9100.0..9800.0).contains(&n) { "Public Administration" }
        else { return Value::Null };
    sv(name)
}

/// `options.asOf` (ISO text, default now) is the day the data is read as of; `notice` is the localized secFin.notice text.
pub fn build_financials(facts: &Value, submissions: &Value, as_of: Option<&str>, notice: &str) -> Value {
    let as_of_day: String = as_of.filter(|s| !s.is_empty()).map(|s| slice_utf16(s, 10)).unwrap_or_else(|| ymd(now_ms()));
    let as_of = as_of_day.as_str();
    let mut series: HashMap<&str, (Vec<Rec>, Vec<Rec>)> = HashMap::new();
    let mut instant: Vec<(&str, Option<Rec>)> = Vec::new();
    for (key, names) in TAGS {
        let unit = match key { "eps" => Unit::Eps, "shares" => Unit::Shares, _ => Unit::Currency };
        let rows = records(facts, names, unit, as_of);
        let additive = !["eps", "shares", "publicFloatValue"].contains(&key);
        series.insert(key, (durations(&rows, true, additive), durations(&rows, false, false)));
        instant.push((key, latest(&rows)));
    }
    let max_end = |which: usize| -> Option<String> {
        series.values().flat_map(|s| if which == 0 { s.0.iter() } else { s.1.iter() }).map(|r| r.end.clone()).max()
    };
    let (q_end, y_end) = (max_end(0), max_end(1));
    let mut values: Map<String, Value> = Map::new();
    let names7 = ["eps", "sales", "income", "gross", "operating", "cashflow", "capex"];
    for name in names7 {
        for (kind, count, months, end) in [("Q", 13i64, 3i64, &q_end), ("Y", 6, 12, &y_end)] {
            let source = if kind == "Q" { &series[name].0 } else { &series[name].1 };
            for i in 1..=count {
                let period = end.as_ref().map(|e| shifted(e, (i - 1) * months));
                let current = at(source, period.as_deref());
                let prior = period.as_ref().and_then(|p| at(source, Some(&shifted(p, 12))));
                values.insert(format!("{name}{kind}{i}"), nv(current.map(|r| r.val)));
                values.insert(format!("{name}{kind}Growth{i}"), nv(pct(current.map(|r| r.val), prior.map(|r| r.val))));
            }
            for n in 2..=5usize {
                let growth: Vec<Option<f64>> = (1..=n).map(|i| num(values.get(&format!("{name}{kind}Growth{i}")))).collect();
                values.insert(format!("{name}{kind}AvgGrowth{n}"), nv(mean(&growth)));
                let all = growth.iter().all(|x| x.is_some());
                values.insert(format!("{name}{kind}Acceleration{n}"), if all { Value::Bool(growth.iter().enumerate().all(|(i, v)| i == n - 1 || v.unwrap() > growth[i + 1].unwrap())) } else { Value::Null });
            }
        }
    }
    for name in names7 {
        let q: Vec<Option<f64>> = (1..=4).map(|i| num(values.get(&format!("{name}Q{i}")))).collect();
        values.insert(format!("{name}TTM"), if q.iter().all(|x| x.is_some()) { fval(q.iter().fold(0.0, |s, v| s + v.unwrap())) } else { Value::Null });
    }
    for (key, row) in &instant {
        if let Some(r) = row {
            values.insert(key.to_string(), fval(r.val));
        }
    }
    let v = |values: &Map<String, Value>, k: &str| num(values.get(k));
    let cr = ratio(v(&values, "currentAssets"), v(&values, "currentLiabilities"), 1.0);
    values.insert("currentRatio".into(), nv(cr));
    let de = match (v(&values, "debtLong"), v(&values, "debtCurrent")) {
        (Some(a), Some(b)) => ratio(Some(a + b), v(&values, "equity"), 1.0),
        _ => None,
    };
    values.insert("debtEquity".into(), nv(de));
    for (k, a, b) in [("netMargin", "incomeTTM", "salesTTM"), ("grossMargin", "grossTTM", "salesTTM"), ("operatingMargin", "operatingTTM", "salesTTM")] {
        let r = ratio(v(&values, a), v(&values, b), 100.0);
        values.insert(k.into(), nv(r));
    }
    for (kind, count) in [("Q", 8), ("Y", 6)] {
        for n in 1..=count {
            for (field, name) in [("grossMargin", "gross"), ("operatingMargin", "operating"), ("netMargin", "income")] {
                let r = ratio(v(&values, &format!("{name}{kind}{n}")), v(&values, &format!("sales{kind}{n}")), 100.0);
                values.insert(format!("{field}{kind}{n}"), nv(r));
            }
        }
    }
    let roe = ratio(v(&values, "incomeTTM"), v(&values, "equity"), 100.0);
    values.insert("returnOnEquity".into(), nv(roe));
    let roa = ratio(v(&values, "incomeTTM"), v(&values, "assets"), 100.0);
    values.insert("returnOnAssets".into(), nv(roa));
    let fcf = match (v(&values, "cashflowTTM"), v(&values, "capexTTM")) { (Some(a), Some(b)) => Some(a - b), _ => None };
    values.insert("freeCashflowTTM".into(), nv(fcf));
    // 4.1.0: inputs of the valuation ratios (renderer/valuation.mjs). Every sum needs all of its quarters, otherwise null.
    let quarters = |s: &[Rec], from: i64| -> Option<f64> {
        let a: Vec<Option<f64>> = (from..from + 4).map(|i| q_end.as_ref().and_then(|e| at(s, Some(&shifted(e, i * 3)))).map(|r| r.val)).collect();
        if a.iter().all(|x| x.is_some()) { Some(a.iter().fold(0.0, |s, v| s + v.unwrap())) } else { None }
    };
    let extra = |names: &[&str]| quarters(&durations(&records(facts, names, Unit::Currency, as_of), true, true), 0);
    let da = extra(&["DepreciationDepletionAndAmortization", "DepreciationAmortizationAndAccretionNet", "DepreciationAndAmortization"]);
    let ebitda = match (v(&values, "operatingTTM"), da) { (Some(a), Some(b)) => Some(a + b), _ => None };
    let prior = |key: &str| -> Option<f64> {
        let names = TAGS.iter().find(|t| t.0 == key)?.1;
        let rows: Vec<Rec> = unique(records(facts, names, if key == "shares" { Unit::Shares } else { Unit::Currency }, as_of).into_iter().filter(|r| r.start.as_deref().map_or(true, |s| s.is_empty())).collect());
        let end = latest(&rows)?.end;
        at(&rows, Some(&shifted(&end, 12))).map(|r| r.val)
    };
    let more = [
        ("daTTM", da),
        ("ebitdaTTM", ebitda),
        ("taxTTM", extra(&["IncomeTaxExpenseBenefit"])),
        ("pretaxTTM", extra(&["IncomeLossFromContinuingOperationsBeforeIncomeTaxesExtraordinaryItemsNoncontrollingInterest", "IncomeLossFromContinuingOperationsBeforeIncomeTaxesMinorityInterestAndIncomeLossFromEquityMethodInvestments"])),
        ("incomePriorTTM", quarters(&series["income"].0, 4)),
        ("salesPriorTTM", quarters(&series["sales"].0, 4)),
        ("grossPriorTTM", quarters(&series["gross"].0, 4)),
        ("assetsPrior", prior("assets")),
        ("currentAssetsPrior", prior("currentAssets")),
        ("currentLiabilitiesPrior", prior("currentLiabilities")),
        ("debtLongPrior", prior("debtLong")),
        ("sharesPrior", prior("shares")),
    ];
    for (k, x) in more {
        values.insert(k.into(), nv(x));
    }

    let recent = gp(g(submissions, "filings"), "recent").filter(|r| truthy(Some(r)));
    let mut financial: Vec<Map<String, Value>> = Vec::new();
    let forms = recent.and_then(|r| g(r, "form")).and_then(|f| f.as_array()).cloned().unwrap_or_default();
    for (i, form) in forms.iter().enumerate() {
        let (Some(form), Some(date)) = (form.as_str(), at_str(gp(recent, "filingDate"), i)) else { continue };
        if ["10-Q", "10-K", "20-F", "40-F"].contains(&form) && date <= as_of {
            let mut o = Map::new();
            o.insert("date".into(), sv(date));
            o.insert("form".into(), sv(form));
            if let Some(rd) = fin::at(gp(recent, "reportDate"), i) {
                o.insert("reportDate".into(), rd.clone());
            }
            financial.push(o);
        }
    }
    financial.sort_by(|a, b| b["date"].as_str().cmp(&a["date"].as_str()));
    values.insert("lastFinancialFilingDate".into(), financial.first().map(|f| f["date"].clone()).unwrap_or(Value::Null));
    let sic = g(submissions, "sic");
    values.insert("sic".into(), first_truthy(&[sic]));
    values.insert("industry".into(), first_truthy(&[g(submissions, "sicDescription")]));
    values.insert("industryGroup".into(), if truthy(sic) { let s = js_string(sic); sv(&slice_utf16(&format!("{s:0>4}"), 2)) } else { Value::Null });
    values.insert("sector".into(), sic_sector(sic));
    let address = gp(g(submissions, "addresses"), "business").filter(|a| truthy(Some(a)));
    const US: &str = "AL AK AZ AR CA CO CT DE DC FL GA HI ID IL IN IA KS KY LA ME MD MA MI MN MS MO MT NE NV NH NJ NM NY NC ND OH OK OR PA RI SC SD TN TX UT VT VA WA WV WI WY";
    values.insert("companyName".into(), first_truthy(&[g(submissions, "name"), g(facts, "entityName")]));
    values.insert("website".into(), first_truthy(&[g(submissions, "website")]));
    let soc = gp(address, "stateOrCountry").and_then(|s| s.as_str());
    values.insert("country".into(), if soc.map_or(false, |s| US.split(' ').any(|x| x == s)) { sv("United States") } else { first_truthy(&[gp(address, "stateOrCountryDescription")]) });
    let cik = {
        let c = first_truthy(&[g(facts, "cik"), g(submissions, "cik")]);
        let s = if c.is_null() { String::new() } else { js_string(Some(&c)) };
        format!("{s:0>10}")
    };
    values.insert("cik".into(), sv(&cik));

    let quarter_ends: Vec<Value> = (0..13)
        .map(|i| {
            let end = q_end.as_ref().map(|e| shifted(e, i * 3));
            let a = at(&series["eps"].0, end.as_deref()).map(|r| r.end.clone()).filter(|s| !s.is_empty());
            a.or_else(|| at(&series["sales"].0, end.as_deref()).map(|r| r.end.clone())).map(|s| sv(&s)).unwrap_or(Value::Null)
        })
        .collect();
    let qv = q_end.as_deref().map(sv).unwrap_or(Value::Null);
    let yv = y_end.as_deref().map(sv).unwrap_or(Value::Null);
    let mut periods = Map::new();
    periods.insert("quarterly".into(), qv.clone());
    periods.insert("annual".into(), yv.clone());
    let mut out = Map::new();
    out.insert("source".into(), sv("SEC EDGAR"));
    out.insert("currency".into(), sv("USD"));
    out.insert("asOf".into(), sv(as_of));
    out.insert("qEnd".into(), qv);
    out.insert("yEnd".into(), yv);
    out.insert("latestFiling".into(), financial.first().map(|f| Value::Object(f.clone())).unwrap_or(Value::Null));
    out.insert("values".into(), Value::Object(values));
    out.insert("quarterEnds".into(), Value::Array(quarter_ends));
    out.insert("periods".into(), Value::Object(periods));
    out.insert("notice".into(), sv(notice));
    Value::Object(out)
}
fn at_str(v: Option<&Value>, i: usize) -> Option<&str> {
    fin::at(v, i).and_then(|x| x.as_str())
}
