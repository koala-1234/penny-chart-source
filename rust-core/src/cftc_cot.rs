//! Port of cftc-cot.cjs: CFTC Commitments of Traders history for the 'CFTC 포지션' pane (Socrata, no key).
//! One contract's whole history is one request, cached in `<userData>/cot-cache/<report>-<code>.json` and asked again only when a newer report should be out.
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;

#[path = "fin_common.rs"]
mod fin;
use fin::*;

const BASE: &str = "https://publicreporting.cftc.gov/resource/";
const DAY: i64 = 86_400_000;
const RETRY: i64 = 3 * 3_600_000;
type Groups = &'static [(&'static str, [&'static str; 2])];

fn report(name: &str) -> Option<(&'static str, Groups)> {
    Some(match name {
        "tff" => ("gpe5-46if", &[("assetMgr", ["asset_mgr_positions_long", "asset_mgr_positions_short"]), ("levFunds", ["lev_money_positions_long", "lev_money_positions_short"]), ("dealer", ["dealer_positions_long_all", "dealer_positions_short_all"]), ("other", ["other_rept_positions_long", "other_rept_positions_short"]), ("nonrept", ["nonrept_positions_long_all", "nonrept_positions_short_all"])]),
        "disagg" => ("72hh-3qpy", &[("managedMoney", ["m_money_positions_long_all", "m_money_positions_short_all"]), ("producer", ["prod_merc_positions_long", "prod_merc_positions_short"]), ("swap", ["swap_positions_long_all", "swap__positions_short_all"]), ("other", ["other_rept_positions_long", "other_rept_positions_short"]), ("nonrept", ["nonrept_positions_long_all", "nonrept_positions_short_all"])]),
        "legacy" => ("6dca-aqww", &[("noncomm", ["noncomm_positions_long_all", "noncomm_positions_short_all"]), ("comm", ["comm_positions_long_all", "comm_positions_short_all"]), ("nonrept", ["nonrept_positions_long_all", "nonrept_positions_short_all"])]),
        _ => return None,
    })
}

/// The Tuesday of the newest report that should be out at `now` (published Friday ~20:30 UTC), as 'YYYY-MM-DD'
pub fn expected_report(now: i64) -> String {
    let days = now.div_euclid(DAY);
    let dow = (days.rem_euclid(7) + 4) % 7;
    let mid = days * DAY;
    let mut fri = mid - ((dow - 5 + 7) % 7) * DAY;
    if (now as f64) < fri as f64 + 20.5 * 3_600_000.0 {
        fri -= 7 * DAY;
    }
    ymd(fri - 3 * DAY)
}

/// Socrata rows -> [{d, oi, g:{group:[long,short]}}], oldest first, one per date
pub fn parse_rows(rep: &str, rows: &Value) -> Result<Value, String> {
    let (_, groups) = report(rep).ok_or_else(|| format!("unknown report {rep}"))?;
    let mut by: BTreeMap<String, Value> = BTreeMap::new();
    for r in rows.as_array().map(|a| a.as_slice()).unwrap_or(&[]) {
        let d = slice_utf16(&str_or_empty(g(r, "report_date_as_yyyy_mm_dd")), 10);
        if !(d.len() == 10 && d.as_bytes()[4] == b'-' && d.as_bytes()[7] == b'-' && d.bytes().enumerate().all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit())) {
            continue;
        }
        let mut gm = Map::new();
        for (k, [a, b]) in groups {
            let (l, s) = (js_to_number(g(r, a)), js_to_number(g(r, b)));
            if l.is_finite() && s.is_finite() {
                gm.insert(k.to_string(), Value::Array(vec![fval(l), fval(s)]));
            }
        }
        let oi = js_to_number(g(r, "open_interest_all"));
        let mut o = Map::new();
        o.insert("d".into(), sv(&d));
        o.insert("oi".into(), if oi.is_finite() { fval(oi) } else { Value::Null });
        o.insert("g".into(), Value::Object(gm));
        by.insert(d, Value::Object(o));
    }
    Ok(Value::Array(by.into_values().collect()))
}

pub struct Cot {
    dir: PathBuf,
    running: Jobs,
}

impl Cot {
    pub fn new(root: &std::path::Path) -> Self {
        Cot { dir: root.join("cot-cache"), running: Jobs::default() }
    }
    fn file(&self, rep: &str, code: &str) -> PathBuf {
        self.dir.join(format!("{rep}-{code}.json"))
    }
    fn read(f: &std::path::Path) -> Option<Value> {
        serde_json::from_slice(&std::fs::read(f).ok()?).ok()
    }
    fn write(&self, f: &std::path::Path, v: &Value) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        write_replace(f, jsjson::stringify(v).as_bytes())
    }
    async fn download(&self, rep: &str, code: &str) -> Result<(String, Value), String> {
        let (id, groups) = report(rep).unwrap();
        let mut cols = vec!["report_date_as_yyyy_mm_dd".to_string(), "market_and_exchange_names".into(), "open_interest_all".into()];
        for (_, [a, b]) in groups {
            cols.push(a.to_string());
            cols.push(b.to_string());
        }
        let q = crate::http::query(&[("$select", cols.join(",")), ("$where", format!("cftc_contract_market_code='{code}'")), ("$order", "report_date_as_yyyy_mm_dd ASC".into()), ("$limit", "5000".into())]);
        let r = fetch(crate::http::Request::get(format!("{BASE}{id}.json?{q}")).timeout(30000)).await?;
        if !r.ok() {
            return Err(format!("CFTC HTTP {}", r.status));
        }
        let rows = json_body(&r)?;
        let Some(list) = rows.as_array() else { return Err("CFTC: unexpected answer".into()) };
        let name = js_trim(&str_or_empty(list.last().and_then(|l| g(l, "market_and_exchange_names")))).to_string();
        Ok((name, parse_rows(rep, &rows)?))
    }

    /// {report, code} -> {name, rows, fetchedAt, report, code, stale?, error?}
    pub async fn history(&self, params: &Value) -> Result<Value, String> {
        let code = str_or_empty(g(params, "code")).to_uppercase();
        let rep = g(params, "report").and_then(|r| r.as_str()).unwrap_or("").to_string();
        if report(&rep).is_none() {
            return Err("unknown report".into());
        }
        if code.chars().count() != 6 || !code.chars().all(upper_digit) {
            return Err("bad contract code".into());
        }
        let f = self.file(&rep, &code);
        let hit = Self::read(&f);
        let now = now_ms();
        let last = hit.as_ref().and_then(|h| g(h, "rows")).and_then(|r| r.as_array()).and_then(|r| r.last()).and_then(|r| g(r, "d")).and_then(|d| d.as_str()).unwrap_or("").to_string();
        let tag = |base: &Value, extra: Vec<(&str, Option<Value>)>| spread(Some(base), extra);
        if let Some(h) = &hit {
            let fetched = if truthy(g(h, "fetchedAt")) { js_to_number(g(h, "fetchedAt")) } else { 0.0 };
            if last >= expected_report(now) || (now as f64 - fetched) < RETRY as f64 {
                return Ok(tag(h, vec![("report", Some(sv(&rep))), ("code", Some(sv(&code)))]));
            }
        }
        let key = format!("{rep}|{code}");
        self.running
            .run(&key, async {
                let attempt: Result<Value, String> = async {
                    let (name, rows) = self.download(&rep, &code).await?;
                    if rows.as_array().map_or(true, |r| r.is_empty()) {
                        return Err(format!("CFTC: no rows for {code}"));
                    }
                    let mut v = Map::new();
                    v.insert("name".into(), sv(&name));
                    v.insert("rows".into(), rows);
                    v.insert("fetchedAt".into(), Value::from(now_ms()));
                    let v = Value::Object(v);
                    self.write(&f, &v).map_err(|e| e.to_string())?;
                    Ok(tag(&v, vec![("report", Some(sv(&rep))), ("code", Some(sv(&code)))]))
                }
                .await;
                match attempt {
                    Ok(v) => Ok(v),
                    Err(e) => match &hit {
                        Some(h) if g(h, "rows").and_then(|r| r.as_array()).map_or(false, |r| !r.is_empty()) => {
                            let v = tag(h, vec![("fetchedAt", Some(Value::from(now_ms())))]);
                            let _ = self.write(&f, &v);
                            Ok(tag(&v, vec![("report", Some(sv(&rep))), ("code", Some(sv(&code))), ("stale", Some(Value::Bool(true))), ("error", Some(sv(&e)))]))
                        }
                        _ => Err(e),
                    },
                }
            })
            .await
    }
}
