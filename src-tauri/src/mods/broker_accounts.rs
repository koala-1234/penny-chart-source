//! Port of `broker-accounts.cjs`: holdings of a connected broker account (read-only inquiries), the 총합 aggregate over
//! every account, and the Toss holdings converter. No IPC channels (broker_backend.rs: `account:aggregate`,
//! `account:broker`).
//!
//! Exports for other Rust modules: `normalize_account`, `fetch_account`, `aggregate_accounts`, `from_toss`
//! (toss_backend::aggregate_accounts_with takes `from_toss_value`).
//! Differences: none known (`receivedAt` uses the frozen clock in tests).
use super::broker_common::{self as bc, num, or, s, truthy};
use super::broker_engine::{AnyEngine, R};
use super::broker_flow::number;
use super::main_locale::l;
use serde_json::{json, Map, Value};

fn rows(v: Option<&Value>) -> Vec<Value> {
    match v {
        Some(Value::Array(a)) => a.clone(),
        Some(x) if truthy(Some(x)) => vec![x.clone()],
        _ => vec![],
    }
}
fn nv(v: Option<&Value>) -> Value {
    number(v).map(num).unwrap_or(Value::Null)
}
fn strip_a(t: &str) -> String {
    let b = t.as_bytes();
    if b.len() > 1 && b[0] == b'A' && b[1].is_ascii_digit() {
        t[1..].to_string()
    } else {
        t.to_string()
    }
}
/// `holding(symbol, name, quantity, cost, value, profit, currency='KRW')`; `currency` None = undefined (default)
pub fn holding(symbol: Option<&Value>, name: Option<&Value>, quantity: Option<&Value>, cost: Option<&Value>, value: Option<&Value>, profit: Option<&Value>, currency: Option<&Value>) -> Value {
    let sym = if truthy(symbol) { s(symbol) } else { String::new() };
    let nm = if truthy(name) { s(name) } else { String::new() };
    json!({"symbol": strip_a(&sym), "name": nm, "quantity": nv(quantity), "purchaseAmount": nv(cost), "marketValue": nv(value), "profitLoss": nv(profit), "currency": currency.cloned().unwrap_or(json!("KRW"))})
}
fn name_of(p: &str) -> Option<String> {
    Some(l(match p {
        "kis" => "ui.e0d5b0d362bd",
        "kiwoom" => "ui.44ede0465026",
        "ls" => "ui.d7b8ca5b1613",
        "meritz" => "ui.31e3c8ac23f9",
        "daishin" => "ui.2fa5cc10ab64",
        "kb" => "ui.8a491c34bbb3",
        "toss" => "ui.2652bbefafe8",
        _ => return None,
    }))
}
fn account(provider: &str, items: Vec<Value>, totals: Value, note: String) -> Value {
    json!({"provider": provider, "accountId": format!("{provider}-linked"), "label": format!("{}{}", name_of(provider).unwrap_or_else(|| provider.to_string()), l("ui.24f426cc1677")), "items": items, "totals": totals, "note": note, "scope": l("ui.e3e87ca3d90a"), "complete": true})
}
fn pos(v: Option<&Value>) -> bool {
    number(v).is_some_and(|x| x > 0.0)
}
/// `normalizeAccount(provider, data)`
pub fn normalize_account(provider: &str, data: &Value) -> R<Value> {
    let d = |k: &str| data.get(k);
    match provider {
        "kis" => {
            let sm = rows(d("output2")).into_iter().next().filter(|v| truthy(Some(v))).unwrap_or(json!({}));
            let items = rows(d("output1")).iter().filter(|r| pos(r.get("hldg_qty"))).map(|r| holding(r.get("pdno"), r.get("prdt_name"), r.get("hldg_qty"), r.get("pchs_amt"), r.get("evlu_amt"), r.get("evlu_pfls_amt"), None)).collect();
            Ok(account(provider, items, json!([{"currency": "KRW", "purchaseAmount": nv(sm.get("pchs_amt_smtl_amt")), "marketValue": nv(sm.get("evlu_amt_smtl_amt")), "profitLoss": nv(sm.get("evlu_pfls_smtl_amt")), "cash": nv(sm.get("dnca_tot_amt"))}]), l("ui.4a2bb3d33313")))
        }
        "kiwoom" => {
            let items = rows(d("acnt_evlt_remn_indv_tot")).iter().filter(|r| pos(r.get("rmnd_qty"))).map(|r| holding(r.get("stk_cd"), r.get("stk_nm"), r.get("rmnd_qty"), r.get("pur_amt"), r.get("evlt_amt"), r.get("evltv_prft"), None)).collect();
            Ok(account(provider, items, json!([{"currency": "KRW", "purchaseAmount": nv(d("tot_pur_amt")), "marketValue": nv(d("tot_evlt_amt")), "profitLoss": nv(d("tot_evlt_pl")), "cash": null}]), l("ui.891782adbc58")))
        }
        "ls" => {
            let sm = or(d("t0424OutBlock"), None).cloned().unwrap_or(json!({}));
            let items = rows(d("t0424OutBlock1")).iter().filter(|r| pos(r.get("janqty"))).map(|r| holding(r.get("expcode"), r.get("hname"), r.get("janqty"), r.get("mamt"), r.get("appamt"), r.get("dtsunik"), None)).collect();
            Ok(account(provider, items, json!([{"currency": "KRW", "purchaseAmount": nv(sm.get("mamt")), "marketValue": nv(sm.get("tappamt")), "profitLoss": nv(sm.get("tdtsunik")), "cash": nv(sm.get("sunamt1"))}]), l("ui.a70c9b69732d")))
        }
        "meritz" => {
            let re = |t: &str| t.len() == 7 && t.starts_with('A') && t[1..].bytes().all(|b| b.is_ascii_digit() || b.is_ascii_uppercase());
            let qty = |r: &Value| number(r.get("rmnd_qty")).filter(|x| *x != 0.0).unwrap_or(0.0) + number(r.get("rmnd_dqty")).filter(|x| *x != 0.0).unwrap_or(0.0);
            let items: Vec<Value> = rows(d("data"))
                .iter()
                .filter(|r| re(&s(Some(or(r.get("iscd"), Some(&json!(""))).unwrap()))) && qty(r) > 0.0)
                .map(|r| holding(r.get("iscd"), r.get("isnm"), Some(&num(qty(r))), r.get("byng_amt"), r.get("vltn_amt"), r.get("vltn_prls_amt"), None))
                .collect();
            let sum = |k: &str| {
                if items.iter().all(|r| !r[k].is_null()) {
                    num(items.iter().map(|r| r[k].as_f64().unwrap_or(0.0)).fold(0.0, |a, b| a + b))
                } else {
                    Value::Null
                }
            };
            let totals = json!([{"currency": "KRW", "purchaseAmount": sum("purchaseAmount"), "marketValue": sum("marketValue"), "profitLoss": sum("profitLoss"), "cash": null}]);
            Ok(account(provider, items, totals, l("ui.bc81ebf09332")))
        }
        _ => Err(l("ui.c4803ce49beb")),
    }
}

/// `fetchAccount(engine)` -> the JS return value (an array of accounts; daishin: what the bridge answered)
pub async fn fetch_account(engine: &AnyEngine) -> R<Value> {
    let p = engine.provider();
    if let AnyEngine::Daishin(e) = engine {
        return e.accounts().await;
    }
    let AnyEngine::Broker(e) = engine else { return Err(l("ui.c4803ce49beb")) };
    let acct = e.ps("accountNumber");
    if p == "kis" && !(acct.len() == 10 && acct.bytes().all(|b| b.is_ascii_digit())) {
        return Err(l("ui.742c06646a29"));
    }
    let mut all: Option<Map<String, Value>> = None;
    let mut seen: Vec<String> = vec![];
    let (mut key, mut fk, mut nk, mut continuation) = (String::new(), json!(""), json!(""), String::new());
    for _page in 0..50 {
        let response = match p.as_str() {
            "kis" => {
                let tr = if e.demo() { "VTTC8434R" } else { "TTTC8434R" };
                let q = json!({"CANO": crate::jsutil::slice16(&acct, 8), "ACNT_PRDT_CD": super::broker_engine::slice_range(&acct, 8, usize::MAX), "AFHR_FLPR_YN": "N", "OFL_YN": "", "INQR_DVSN": "02", "UNPR_DVSN": "01", "FUND_STTL_ICLD_YN": "N", "FNCG_AMT_AUTO_RDPT_YN": "N", "PRCS_DVSN": "00", "CTX_AREA_FK100": fk, "CTX_AREA_NK100": nk});
                e.request("/uapi/domestic-stock/v1/trading/inquire-balance", &json!({"tr": tr, "continuation": continuation, "query": q})).await?
            }
            "kiwoom" => e.request("/api/dostk/acnt", &json!({"tr": "kt00018", "continuation": key, "body": {"qry_tp": "1", "dmst_stex_tp": "KRX"}})).await?,
            "ls" => e.request("/stock/accno", &json!({"tr": "t0424", "body": {"t0424InBlock": {"prcgb": "1", "chegb": "2", "dangb": "0", "charge": "0", "cts_expcode": key}}})).await?,
            "meritz" => {
                let mut q = Map::new();
                q.insert("nthn_rmnd_incu_yn".into(), json!("N"));
                if !key.is_empty() {
                    q.insert("tr_cont".into(), json!("1"));
                    q.insert("tr_cont_key".into(), json!(key));
                }
                e.request("/accounts/v1/me/holdings", &json!({"query": q})).await?
            }
            _ => return Err(l("ui.c4803ce49beb")),
        };
        let d = response.data.clone();
        let list_key = match p.as_str() {
            "kis" => "output1",
            "kiwoom" => "acnt_evlt_remn_indv_tot",
            "ls" => "t0424OutBlock1",
            _ => "data",
        };
        if all.is_none() {
            let mut m = match &d {
                Value::Object(o) => o.clone(),
                _ => Map::new(),
            };
            m.insert(list_key.into(), json!([]));
            all = Some(m);
        }
        if let Some(Value::Array(a)) = all.as_mut().unwrap().get_mut(list_key) {
            a.extend(rows(d.get(list_key)));
        }
        let mut more = false;
        if p == "kis" {
            more = matches!(response.header("tr_cont").as_deref(), Some("M") | Some("F"));
            fk = or(d.get("ctx_area_fk100"), Some(&json!(""))).cloned().unwrap();
            nk = or(d.get("ctx_area_nk100"), Some(&json!(""))).cloned().unwrap();
            key = format!("{}|{}", s(Some(&fk)), s(Some(&nk)));
            continuation = "N".into();
        }
        if p == "kiwoom" {
            more = response.header("cont-yn").as_deref() == Some("Y");
            key = response.header("next-key").unwrap_or_default();
        }
        if p == "ls" {
            let c = g2(d.get("t0424OutBlock"), "cts_expcode");
            key = bc::trim(&s(Some(or(c, Some(&json!(""))).unwrap())));
            more = !key.is_empty();
        }
        if p == "meritz" && s(d.get("tr_cont")) == "1" {
            return Err(l("ui.40f1f5dfa8c0"));
        }
        if !more {
            let mut result = normalize_account(&p, &Value::Object(all.take().unwrap()))?;
            if p == "meritz" {
                let dep = e.request("/accounts/v1/me/deposit", &json!({})).await?;
                result["totals"][0]["cash"] = nv(g2(dep.data.get("data"), "tfam"));
            }
            return Ok(json!([result]));
        }
        if key.is_empty() || seen.contains(&key) {
            return Err(l("ui.fbfc1030dd38"));
        }
        seen.push(key.clone());
    }
    Err(l("ui.b769867ae2b5"))
}
fn g2<'a>(v: Option<&'a Value>, k: &str) -> Option<&'a Value> {
    v.and_then(|x| x.as_object()).and_then(|m| m.get(k))
}

const KEYS: [&str; 4] = ["purchaseAmount", "marketValue", "profitLoss", "cash"];
/// `aggregateAccounts(accounts, failures)`
pub fn aggregate_accounts(accounts: &[Value], failures: Vec<Value>) -> Value {
    struct M {
        amount: f64,
        known: u32,
        missing: u32,
    }
    struct Cur {
        currency: String,
        accounts: u32,
        m: [M; 4],
    }
    let mut currencies: Vec<Cur> = vec![];
    let mut symbols: Vec<(String, Map<String, Value>)> = vec![];
    let mut seen: Vec<String> = vec![];
    let mut included = vec![];
    for a in accounts {
        let id = format!("{}|{}", s(a.get("provider")), s(a.get("accountId")));
        if seen.contains(&id) {
            continue;
        }
        seen.push(id);
        included.push(a.clone());
        for row in a.get("totals").and_then(Value::as_array).cloned().unwrap_or_default() {
            let c = s(row.get("currency"));
            if !(c.len() == 3 && c.bytes().all(|b| b.is_ascii_uppercase())) {
                continue;
            }
            let idx = match currencies.iter().position(|x| x.currency == c) {
                Some(i) => i,
                None => {
                    currencies.push(Cur { currency: c.clone(), accounts: 0, m: std::array::from_fn(|_| M { amount: 0.0, known: 0, missing: 0 }) });
                    currencies.len() - 1
                }
            };
            let grp = &mut currencies[idx];
            grp.accounts += 1;
            for (i, k) in KEYS.iter().enumerate() {
                match number(row.get(*k)) {
                    None => grp.m[i].missing += 1,
                    Some(x) => {
                        grp.m[i].amount += x;
                        grp.m[i].known += 1;
                    }
                }
            }
        }
        for h in a.get("items").and_then(Value::as_array).cloned().unwrap_or_default() {
            let id = format!("{}|{}", s(h.get("currency")), s(h.get("symbol")));
            let i = match symbols.iter().position(|x| x.0 == id) {
                Some(i) => i,
                None => {
                    let gm = json!({"symbol": h.get("symbol"), "name": h.get("name"), "currency": h.get("currency"), "quantity": 0, "marketValue": 0, "purchaseAmount": 0, "profitLoss": 0, "accounts": []});
                    let mut gm = gm.as_object().cloned().unwrap();
                    for k in ["symbol", "name", "currency"] {
                        if h.get(k).is_none() {
                            gm.remove(k);
                        }
                    }
                    symbols.push((id, gm));
                    symbols.len() - 1
                }
            };
            let gm = &mut symbols[i].1;
            for k in ["quantity", "marketValue", "purchaseAmount", "profitLoss"] {
                let nn = number(h.get(k));
                let cur = gm.get(k).and_then(Value::as_f64);
                gm.insert(k.into(), match (cur, nn) {
                    (Some(c), Some(x)) => num(c + x),
                    _ => Value::Null,
                });
            }
            if let Some(Value::Array(list)) = gm.get_mut("accounts") {
                list.push(a.get("label").cloned().unwrap_or(Value::Null));
            }
        }
    }
    let mut partial_m = false;
    let totals: Vec<Value> = currencies
        .iter()
        .map(|c| {
            let mut o = Map::new();
            o.insert("currency".into(), json!(c.currency));
            o.insert("accounts".into(), json!(c.accounts));
            for (i, k) in KEYS.iter().enumerate() {
                let m = &c.m[i];
                if m.missing != 0 {
                    partial_m = true;
                }
                o.insert(k.to_string(), json!({"amount": if m.known > 0 { num(m.amount) } else { Value::Null }, "known": m.known, "missing": m.missing, "complete": m.missing == 0}));
            }
            let pa = &c.m[0];
            let pl = &c.m[2];
            let rr = if pa.missing == 0 && pl.missing == 0 && pa.known > 0 && pa.amount > 0.0 { num((if pl.known > 0 { pl.amount } else { 0.0 }) / pa.amount) } else { Value::Null };
            o.insert("returnRate".into(), rr);
            Value::Object(o)
        })
        .collect();
    let holdings: Vec<Value> = symbols.into_iter().map(|x| Value::Object(x.1)).collect();
    let partial = !failures.is_empty() || partial_m;
    json!({"accounts": included, "failures": failures, "totals": totals, "holdings": holdings, "receivedAt": bc::iso(bc::now()).unwrap_or_default(), "partial": partial, "note": l("ui.5fe434aa011f")})
}

/// `fromToss(accountMeta, snapshot)`
pub fn from_toss(meta: &Value, snapshot: &Value) -> R<Value> {
    let hs = g2(g2(Some(snapshot), "sections"), "holdings");
    let h = g2(hs, "data");
    if !truthy(h) || truthy(g2(hs, "error")) {
        return Err(l("ui.05022a12d00b"));
    }
    let h = h.unwrap();
    let totals: Vec<Value> = ["KRW", "USD"]
        .iter()
        .map(|c| {
            let k = if *c == "KRW" { "krw" } else { "usd" };
            json!({"currency": c, "purchaseAmount": nv(g2(h.get("totalPurchaseAmount"), k)), "marketValue": nv(g2(g2(h.get("marketValue"), "amount"), k)), "profitLoss": nv(g2(g2(h.get("profitLoss"), "amount"), k)), "cash": null})
        })
        .collect();
    let no = if truthy(meta.get("accountNo")) { meta.get("accountNo") } else { meta.get("accountSeq") };
    let no = s(no);
    let u: Vec<u16> = no.encode_utf16().collect();
    let tail = String::from_utf16_lossy(&u[u.len().saturating_sub(4)..]);
    let items: Vec<Value> = match or(h.get("items"), None) {
        None => vec![],
        Some(Value::Array(a)) => a
            .iter()
            .map(|r| {
                let pa = super::broker_common::nn(g2(r.get("purchaseAmount"), "amount"), r.get("purchaseAmount"));
                holding(r.get("symbol"), r.get("name"), r.get("quantity"), pa, g2(r.get("marketValue"), "amount"), g2(r.get("profitLoss"), "amount"), r.get("currency"))
            })
            .collect(),
        Some(_) => return Err("(h.items || []).map is not a function".into()),
    };
    Ok(json!({"provider": "toss", "accountId": s(meta.get("accountSeq")), "label": format!("{}{tail}", l("ui.5bd6a2afbcd8")), "items": items, "totals": totals, "scope": l("ui.24c4bd73e0e2"), "note": l("ui.5ee59446b431"), "complete": true}))
}
/// for `toss_backend::aggregate_accounts_with`, whose converter cannot fail: a holdings answer that `fromToss` rejects
/// (no data) is returned as `null` (STAGE10-TODO(toss-backend): let the converter fail so it becomes a failure entry).
pub fn from_toss_value(meta: &Value, snapshot: &Value) -> Value {
    from_toss(meta, snapshot).unwrap_or(Value::Null)
}
