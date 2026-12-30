//! Port of toss-flow.cjs: Toss investor-trading and program-trades records -> one screen model.
//! Missing values stay null (never a fabricated zero). The localized note text comes from the proxy (L10N in JS).
use anyhow::{bail, Result};
use serde_json::{json, Map, Value};

#[path = "prefs_jsjson.rs"]
mod js;
#[path = "stage2_util.rs"]
mod util;

/// property read like JS `v.key` / `v?.key`: undefined (None) for anything that is not an object
fn field<'a>(v: &'a Value, k: &str) -> Option<&'a Value> {
    js::get(v, k)
}

/// `num()` of the JS: null/undefined/blank -> null, "1,234" -> 1234, anything that is not a finite number -> null
fn num(v: Option<&Value>) -> Option<f64> {
    let v = v?;
    if v.is_null() {
        return None;
    }
    let s = js::to_js_string(v);
    let t = js::trim(&s);
    if t.is_empty() {
        return None;
    }
    let n = js::to_number(Some(&Value::String(t.replace(',', ""))));
    n.is_finite().then_some(n)
}

fn day_of(v: Option<&Value>) -> Option<String> {
    let s = if js::truthy(v) { js::to_js_string(v.unwrap()) } else { String::new() };
    let b = s.as_bytes();
    let ok = b.len() == 10 && b.iter().enumerate().all(|(i, c)| if i == 4 || i == 7 { *c == b'-' } else { c.is_ascii_digit() });
    ok.then_some(s)
}

fn jn(n: Option<f64>) -> Value {
    n.map(js::num).unwrap_or(Value::Null)
}

fn records<'a>(v: &'a Value) -> Result<Vec<&'a Value>> {
    match field(v, "records") {
        None | Some(Value::Null) | Some(Value::Bool(false)) => Ok(vec![]),
        Some(Value::Array(a)) => Ok(a.iter().collect()),
        Some(o) if !js::truthy(Some(o)) => Ok(vec![]),
        Some(_) => bail!("(intermediate value).map is not a function"),
    }
}

fn cell(r: &Value, k: &str) -> Result<Option<f64>> {
    // r.individual ? num(r.individual.netBuyVolume) : null
    let o = field(r, k);
    Ok(if js::truthy(o) { num(field(o.unwrap(), "netBuyVolume")) } else { None })
}

fn pick(r: &Value, outer: &str) -> Option<f64> {
    // r.foreigner?.netBuyVolume
    field(r, outer).and_then(|o| num(field(o, "netBuyVolume")))
}

fn text(n: Option<f64>) -> String {
    n.map(js::num_to_string).unwrap_or_default()
}

/// `investor` / `program`: the raw Toss responses (null allowed); `symbol` is echoed as given.
pub fn normalize(investor: &Value, program: &Value, symbol: &Value, now: f64, note: &str) -> Result<Value> {
    let today = util::utc_day(now, 9.0 * 3_600_000.0);
    let mut inv: Vec<(String, Value, Option<f64>, Option<f64>, Option<f64>, bool)> = vec![];
    for r in records(investor)? {
        if r.is_null() {
            bail!("Cannot read properties of null (reading 'date')");
        }
        let date = day_of(field(r, "date"));
        let (ind, frn, ins) = (cell(r, "individual")?, pick(r, "foreigner"), pick(r, "institution"));
        let upd = field(r, "updatedAt");
        let upd = if js::truthy(upd) { upd.unwrap().clone() } else { Value::Null };
        let prov = date.as_deref() == Some(today.as_str());
        if let Some(d) = date {
            if ind.is_some() || frn.is_some() || ins.is_some() {
                inv.push((d, upd, ind, frn, ins, prov));
            }
        }
    }
    let mut prog: Vec<(String, Option<f64>, Option<f64>, Option<f64>, bool)> = vec![];
    for r in records(program)? {
        if r.is_null() {
            bail!("Cannot read properties of null (reading 'arbitrage')");
        }
        let arb = cell(r, "arbitrage")?;
        let non = cell(r, "nonArbitrage")?;
        let total = match (arb, non) { (Some(a), Some(b)) => Some(a + b), _ => None };
        let date = day_of(field(r, "date"));
        let prov = date.as_deref() == Some(today.as_str());
        if let Some(d) = date {
            if arb.is_some() || non.is_some() {
                prog.push((d, arb, non, total, prov));
            }
        }
    }
    let inv_row = |x: &(String, Value, Option<f64>, Option<f64>, Option<f64>, bool)| {
        json!({"date": x.0, "updatedAt": x.1, "individual": jn(x.2), "foreign": jn(x.3), "institution": jn(x.4), "provisional": x.5})
    };
    let prog_row = |x: &(String, Option<f64>, Option<f64>, Option<f64>, bool)| {
        json!({"date": x.0, "arbitrage": jn(x.1), "nonArbitrage": jn(x.2), "total": jn(x.3), "provisional": x.4})
    };
    let li = inv.first();
    let lp = prog.first();
    let fingerprint = [
        if js::truthy(Some(symbol)) || !symbol.is_null() { js::to_js_string(symbol) } else { String::new() },
        li.map(|x| x.0.clone()).unwrap_or_default(),
        text(li.and_then(|x| x.2)),
        text(li.and_then(|x| x.3)),
        text(li.and_then(|x| x.4)),
        lp.map(|x| x.0.clone()).unwrap_or_default(),
        text(lp.and_then(|x| x.1)),
        text(lp.and_then(|x| x.2)),
    ]
    .join("|");
    let mut out = Map::new();
    out.insert("provider".into(), json!("toss"));
    out.insert("symbol".into(), symbol.clone());
    out.insert("unit".into(), json!("shares"));
    out.insert("venue".into(), json!({"investor": "KRX+NXT", "program": "KRX"}));
    out.insert("receivedAt".into(), json!(util::iso(now).ok_or_else(|| anyhow::anyhow!("Invalid time value"))?));
    out.insert("investor".into(), json!({"rows": inv.iter().take(10).map(inv_row).collect::<Vec<_>>(), "latest": li.map(inv_row).unwrap_or(Value::Null)}));
    out.insert("program".into(), json!({"rows": prog.iter().take(10).map(prog_row).collect::<Vec<_>>(), "latest": lp.map(prog_row).unwrap_or(Value::Null)}));
    out.insert("fingerprint".into(), json!(fingerprint));
    out.insert("note".into(), json!(note));
    Ok(Value::Object(out))
}

/// `num` exposed for toss-backend (`module.exports.num`)
pub fn num_value(v: &Value) -> Option<f64> {
    num(Some(v))
}

/// `kstDay` exposed for toss-backend
pub fn kst_day(now: f64) -> String {
    util::utc_day(now, 9.0 * 3_600_000.0)
}

pub fn to_text(v: &Value) -> String {
    js::stringify(v, 0)
}
