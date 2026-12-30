//! Port of `broker-executions.cjs`: filled orders (체결) of a 한국투자 / 키움 account for the trade journal, read-only.
//! `fetch_executions(engine, opts, journal)`: `journal` carries trade-journal's `normalize(record)` and `hash(parts)`,
//! which live in the journal batch (broker_backend passes `trade_journal::normalize` / `trade_journal::hash` in the app).
//! No IPC channels; broker_backend `executions()` calls it.
//! Differences: the JS `clock` option is a number here (`opts.now`, default `Date.now()`).
use super::broker_common::{self as bc, or, s};
use super::broker_engine::{AnyEngine, R};
use super::main_locale::l;
use serde_json::{json, Map, Value};
use std::sync::Arc;

/// trade-journal.cjs functions the executions need.
#[derive(Clone)]
pub struct JournalFns {
    /// `normalize(record)` -> the journal record or null (`None`)
    pub normalize: Arc<dyn Fn(Value) -> Option<Value> + Send + Sync>,
    /// `hash(parts)` (parts is a JSON array)
    pub hash: Arc<dyn Fn(&Value) -> String + Send + Sync>,
}

/// options of `fetchExecutions(engine, {clock, backfill, maxPages})`
#[derive(Clone, Debug)]
pub struct ExecOpts {
    pub now: f64,
    pub backfill: bool,
    pub max_pages: usize,
}
impl ExecOpts {
    /// from the JS options object (`clock` is not transferable: `now` = Date.now())
    pub fn from_value(v: &Value) -> ExecOpts {
        ExecOpts {
            now: v.get("now").and_then(Value::as_f64).unwrap_or_else(bc::now),
            backfill: bc::truthy(v.get("backfill")),
            max_pages: v.get("maxPages").and_then(Value::as_f64).map(|x| x.max(0.0) as usize).unwrap_or(40),
        }
    }
}

/// `fetchExecutions(engine, options)` -> {records, warnings}
pub async fn fetch_executions(engine: &AnyEngine, o: &ExecOpts, journal: &JournalFns) -> R<Value> {
    let p = engine.provider();
    let e = match engine {
        AnyEngine::Broker(e) if p == "kis" || p == "kiwoom" => e.clone(),
        _ => return Err(l("ui.ef56c62b8b4b")),
    };
    if e.ps("appKey").is_empty() || e.ps("appSecret").is_empty() {
        return Err(l("ui.348fbebb18b8"));
    }
    let acct = e.ps("accountNumber");
    if p == "kis" && !(acct.len() == 10 && acct.bytes().all(|b| b.is_ascii_digit())) {
        return Err(l("ui.58b3ebd109e6"));
    }
    let demo = e.demo();
    let today = bc::kst_day(o.now)?;
    let id_part = if !acct.is_empty() { acct.clone() } else { e.ps("appKey") };
    let label = format!(
        "{}{}{}",
        if p == "kis" { l("ui.1c96eb6d592c") } else { l("ui.def4ac54ac76") },
        if !acct.is_empty() { format!("{}{}", l("ui.196377952a54"), super::broker_engine::slice_range(&acct, 4, 8)) } else { l("ui.b920f147e9c5") },
        if demo { l("ui.9a31280dd054") } else { String::new() }
    );
    let base = json!({"provider": p, "demo": demo, "accountId": (journal.hash)(&json!([p, id_part, demo])), "accountLabel": label, "currency": "KRW", "kind": "aggregate"});
    let (mut records, mut warnings) = (vec![], vec![]);
    let (mut continuation, mut fk, mut nk) = (json!(""), json!(""), json!(""));
    let mut seen: Vec<String> = vec![];
    for i in 0..o.max_pages {
        let req = if p == "kis" {
            let start = if o.backfill { bc::kst_day(o.now - 89.0 * 86_400_000.0)? } else { today.clone() };
            let mut q = Map::new();
            for (k, v) in [
                ("CANO", json!(crate::jsutil::slice16(&acct, 8))),
                ("ACNT_PRDT_CD", json!(super::broker_engine::slice_range(&acct, 8, usize::MAX))),
                ("INQR_STRT_DT", json!(start.replace('-', ""))),
                ("INQR_END_DT", json!(today.replace('-', ""))),
                ("SLL_BUY_DVSN_CD", json!("00")),
                ("INQR_DVSN", json!("00")),
                ("PDNO", json!("")),
                ("CCLD_DVSN", json!("00")),
                ("ORD_GNO_BRNO", json!("")),
                ("ODNO", json!("")),
                ("INQR_DVSN_3", json!("00")),
                ("INQR_DVSN_1", json!("")),
                ("CTX_AREA_FK100", fk.clone()),
                ("CTX_AREA_NK100", nk.clone()),
            ] {
                q.insert(k.into(), v);
            }
            if !demo {
                q.insert("EXCG_ID_DVSN_CD".into(), json!("KRX"));
            }
            json!({"tr": format!("{}TTC0081R", if demo { "V" } else { "T" }), "continuation": continuation, "query": q})
        } else {
            json!({"tr": "ka10076", "continuation": continuation, "body": {"stk_cd": "", "qry_tp": "0", "sell_tp": "0", "ord_no": "", "stex_tp": if demo { "1" } else { "0" }}})
        };
        let r = e.request(if p == "kis" { "/uapi/domestic-stock/v1/trading/inquire-daily-ccld" } else { "/api/dostk/acnt" }, &req).await?;
        let data = &r.data;
        let bad = if p == "kis" { s(data.get("rt_cd")) != "0" } else { data.get("return_code").is_some() && bc::n(data.get("return_code")) != 0.0 };
        if bad {
            return Err(l("ui.8a5919cc820a"));
        }
        let rows = data.get(if p == "kis" { "output1" } else { "cntr" });
        let Some(Value::Array(rows)) = rows else { return Err(l("ui.a39b07d5f61c")) };
        for r in rows {
            let kis = p == "kis";
            let f = |a: &str, b: &str| r.get(if kis { a } else { b }).cloned();
            let side = if kis {
                match r.get("sll_buy_dvsn_cd") {
                    Some(Value::String(x)) if x == "02" => "BUY",
                    Some(Value::String(x)) if x == "01" => "SELL",
                    _ => "",
                }
            } else {
                let t = s(r.get("io_tp_nm"));
                if t.contains("매수") {
                    "BUY"
                } else if t.contains("매도") {
                    "SELL"
                } else {
                    ""
                }
            };
            let mut rec = base.as_object().cloned().unwrap();
            let mut put = |k: &str, v: Option<Value>| {
                match v {
                    Some(v) => rec.insert(k.into(), v),
                    None => rec.shift_remove(k),
                };
            };
            put("orderId", f("odno", "ord_no"));
            put("symbol", f("pdno", "stk_cd"));
            put("name", f("prdt_name", "stk_nm"));
            put("side", Some(json!(side)));
            put("quantity", f("tot_ccld_qty", "cntr_qty"));
            put("price", f("avg_prvs", "cntr_pric"));
            put("tradeDate", if kis { r.get("ord_dt").cloned() } else { Some(json!(today)) });
            put("fee", if kis { Some(Value::Null) } else { r.get("tdy_trde_cmsn").cloned() });
            put("tax", if kis { Some(Value::Null) } else { r.get("tdy_trde_tax").cloned() });
            if let Some(x) = (journal.normalize)(Value::Object(rec)) {
                records.push(x);
            }
        }
        if p == "kis" {
            if !matches!(r.header("tr_cont").as_deref(), Some("M") | Some("F")) {
                break;
            }
            fk = or(data.get("ctx_area_fk100"), Some(&json!(""))).cloned().unwrap();
            nk = or(data.get("ctx_area_nk100"), Some(&json!(""))).cloned().unwrap();
            continuation = json!("N");
        } else {
            if r.header("cont-yn").as_deref() != Some("Y") {
                break;
            }
            continuation = json!(r.header("next-key").unwrap_or_default());
        }
        let token = if p == "kis" { bc::stringify(&json!([fk, nk])) } else { s(Some(&continuation)) };
        if token.is_empty() || seen.contains(&token) {
            warnings.push(json!(l("ui.2745fe4fbf75")));
            break;
        }
        seen.push(token);
        if i + 1 == o.max_pages {
            warnings.push(json!(l("ui.179057dbac33")));
        }
    }
    warnings.push(json!(if p == "kis" { l("ui.03c7a57e0835") } else { l("ui.52f80a4051dd") }));
    Ok(json!({"records": records, "warnings": warnings}))
}
