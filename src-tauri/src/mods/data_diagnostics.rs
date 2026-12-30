//! Port of `data-diagnostics.cjs` (used by toss-backend's `data:diagnostics*` channels; no channels of its own):
//! `clean`, `count`, `report_activity` and `overview` (the `get()` snapshot built from toss-backend's control state).
//! STAGE10-TODO(market-regime, compass-history): `inspect()` runs `renderer/market-regime.mjs` (`marketBars`,
//! `analyzeMarket`) over compass-history reads for all S&P 500 symbols; neither is in Rust yet, so `inspect` here only
//! returns the snapshot (`Diagnostics::set_inspection` takes a result computed elsewhere). The toss-backend porter wires it.
//! Difference: keys whose JS value is `undefined` (e.g. `auto.enabled` when the control has no `autoEnabled`) are left out.
use super::main_locale::t;
use super::ui_common::{falsy, num, to_number};
use crate::jsutil::{js_string, slice16};
use serde_json::{json, Map, Value};
use std::sync::{Mutex, OnceLock};

/// `clean(value)`: hides bearer tokens and secret query values, at most 220 UTF-16 units.
pub fn clean(value: &Value) -> String {
    static B: OnceLock<regex::Regex> = OnceLock::new();
    static Q: OnceLock<regex::Regex> = OnceLock::new();
    let s = if falsy(value) { String::new() } else { js_string(value) };
    let b = B.get_or_init(|| regex::Regex::new(r#"(?i)Bearer[\s\u{FEFF}]+[^\s\u{FEFF}"']+"#).unwrap());
    let q = Q.get_or_init(|| regex::Regex::new(r"(?i)([?&](?:token|key|secret|authorization)=)[^&\s\u{FEFF}]+").unwrap());
    let s = b.replace_all(&s, "Bearer [숨김]");
    let s = q.replace_all(&s, "${1}[숨김]");
    slice16(&s, 220)
}

fn or_str(v: Option<&Value>, d: &str) -> String {
    match v {
        Some(x) if !falsy(x) => js_string(x),
        _ => d.to_string(),
    }
}

/// `count(tasks)`
pub fn count(tasks: Option<&Value>) -> Value {
    let mut out = Map::new();
    for t in tasks.and_then(|v| v.as_array()).cloned().unwrap_or_default() {
        let k = format!("{} · {}", or_str(t.get("interval"), &super::main_locale::t("en103.main.diag.minuteBars", &[])), or_str(t.get("status"), "unknown"));
        let n = out.get(&k).and_then(|v| v.as_i64()).unwrap_or(0) + 1;
        out.insert(k, json!(n));
    }
    Value::Object(out)
}

fn now_ms() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as f64).unwrap_or(0.0)
}
fn or_val(v: Option<&Value>, d: Value) -> Value {
    match v {
        Some(x) if !falsy(x) => x.clone(),
        _ => d,
    }
}
fn put_opt(m: &mut Map<String, Value>, k: &str, v: Option<&Value>) {
    if let Some(v) = v {
        m.insert(k.into(), v.clone());
    }
}

pub struct Diagnostics {
    sp500: Vec<Value>,
    activity: Mutex<Map<String, Value>>,
    scan: Mutex<Option<(u64, u64)>>,
    last: Mutex<Option<Value>>,
}

impl Diagnostics {
    /// `root` = app root (history-packs.json).
    pub fn new(root: &std::path::Path) -> Diagnostics {
        let sp500 = penny_core::history_packs::load(&root.join("history-packs.json"))
            .ok()
            .and_then(|p| p.into_iter().find(|x| x["id"] == "sp500"))
            .and_then(|p| p["symbols"].as_array().cloned())
            .unwrap_or_default();
        Diagnostics { sp500, activity: Mutex::new(Map::new()), scan: Mutex::new(None), last: Mutex::new(None) }
    }
    /// `reportActivity(p)`; `p` None = undefined.
    pub fn report_activity(&self, p: Option<&Value>) -> Result<Value, String> {
        let Some(p) = p.filter(|p| !p.is_null()) else {
            return Err(format!("Cannot read properties of {} (reading 'kind')", if p.is_some() { "null" } else { "undefined" }));
        };
        if p.get("kind") != Some(&json!("compass")) {
            return Err(t("en103.main.diag.unsupported", &[]));
        }
        static SYM: OnceLock<regex::Regex> = OnceLock::new();
        let sym_ok = SYM.get_or_init(|| regex::Regex::new(r"^[A-Z0-9.-]{0,20}$").unwrap()).is_match(&or_str(p.get("symbol"), ""));
        let mut row = Map::new();
        row.insert("kind".into(), json!("compass"));
        row.insert("phase".into(), json!(slice16(&or_str(p.get("phase"), ""), 30)));
        row.insert("provider".into(), json!(slice16(&or_str(p.get("provider"), ""), 20)));
        row.insert("universe".into(), json!(slice16(&or_str(p.get("universe"), ""), 40)));
        if sym_ok {
            put_opt(&mut row, "symbol", p.get("symbol"));
        } else {
            row.insert("symbol".into(), json!(""));
        }
        row.insert("at".into(), num(now_ms()));
        for k in ["checked", "total", "updated", "failed"] {
            let n = p.get(k).map(to_number).unwrap_or(f64::NAN);
            let n = if n.is_nan() || n == 0.0 { 0.0 } else { n };
            row.insert(k.into(), num(n.max(0.0)));
        }
        self.activity.lock().unwrap().insert("compass".into(), Value::Object(row));
        Ok(json!({"ok": true}))
    }
    /// Result of an inspection done elsewhere (see STAGE10-TODO above).
    pub fn set_inspection(&self, last: Value) {
        *self.last.lock().unwrap() = Some(last);
    }
    pub fn set_scan(&self, scan: Option<(u64, u64)>) {
        *self.scan.lock().unwrap() = scan;
    }
    /// `get()` / `overview()` with `control` = toss-backend's `getControl()`.
    pub fn overview(&self, c: &Value) -> Value {
        let set: Vec<&Value> = self.sp500.iter().collect();
        let empty = json!({});
        let obj = |k: &str| c.get(k).filter(|v| !falsy(v)).unwrap_or(&empty).clone();
        let (download, alpaca, yahoo) = (obj("download"), obj("alpaca"), obj("yahoo"));
        let in_sp = |tasks: Option<&Value>| -> Value {
            Value::Array(tasks.and_then(|v| v.as_array()).cloned().unwrap_or_default().into_iter().filter(|t| t.get("symbol").is_some_and(|s| set.contains(&s))).collect())
        };
        let (daily, intra) = (in_sp(download.get("tasks")), in_sp(alpaca.get("tasks")));
        let simple = |s: &Value| -> Map<String, Value> {
            let errs = s.get("errors").filter(|v| !falsy(v)).and_then(|v| v.as_array()).cloned().unwrap_or_default();
            let tail = &errs[errs.len().saturating_sub(8)..];
            let mut m = Map::new();
            m.insert("status".into(), or_val(s.get("status"), json!("idle")));
            m.insert("paused".into(), json!(s.get("userPaused").is_some_and(|v| !falsy(v))));
            m.insert("symbol".into(), or_val(s.get("symbol"), json!("")));
            m.insert("retryAt".into(), or_val(s.get("retryAt"), Value::Null));
            m.insert("rows".into(), or_val(s.get("rows"), json!(0)));
            m.insert("pages".into(), or_val(s.get("pages"), json!(0)));
            m.insert(
                "errors".into(),
                Value::Array(
                    tail.iter()
                        .map(|e| json!({"symbol": or_val(e.get("symbol"), json!("")), "at": or_val(e.get("at"), Value::Null), "message": clean(e.get("message").unwrap_or(&Value::Null))}))
                        .collect(),
                ),
            );
            m
        };
        let len = |v: Option<&Value>| or_val(v.and_then(|x| x.as_array()).map(|a| json!(a.len())).as_ref(), json!(0));
        let sel = c.get("selection").cloned().unwrap_or(Value::Null);
        let has = |k: &str, x: &str| sel.get(k).and_then(|v| v.as_array()).is_some_and(|a| a.iter().any(|y| y == x));
        let mut auto = Map::new();
        put_opt(&mut auto, "enabled", c.get("autoEnabled"));
        put_opt(&mut auto, "mockMode", c.get("mockMode"));
        put_opt(&mut auto, "tossConfigured", c.get("tossConfigured"));
        put_opt(&mut auto, "alpacaConfigured", c.get("alpacaConfigured"));
        auto.insert("sp500Selected".into(), json!(has("packs", "sp500")));
        auto.insert("dailySelected".into(), json!(has("intervals", "1d")));
        auto.insert("minuteSelected".into(), json!(has("intervals", "1m")));
        put_opt(&mut auto, "selection", c.get("selection"));
        auto.insert("startDelaySeconds".into(), json!(6));
        auto.insert("dailyTopUpAt".into(), or_val(download.get("dailyTopUpAt"), Value::Null));
        let refresh = download.get("dailyRefresh").and_then(|v| v.as_array()).cloned();
        auto.insert(
            "warmup".into(),
            json!({
                "date": or_val(download.get("dailyRefreshDate"), Value::Null),
                "total": refresh.as_ref().map(|a| a.len()).unwrap_or(0),
                "done": refresh.as_ref().map(|a| a.iter().filter(|t| t.get("status") == Some(&json!("done"))).count()).unwrap_or(0),
            }),
        );
        let mut toss = simple(&download);
        toss.insert("total".into(), len(download.get("tasks")));
        toss.insert("counts".into(), count(download.get("tasks")));
        toss.insert("sp500".into(), count(Some(&daily)));
        let mut alp = simple(&alpaca);
        alp.insert("total".into(), len(alpaca.get("tasks")));
        alp.insert("counts".into(), count(alpaca.get("tasks")));
        alp.insert("sp500".into(), count(Some(&intra)));
        let mut yh = simple(&yahoo);
        yh.insert("enabled".into(), json!(yahoo.get("enabled") != Some(&json!(false))));
        yh.insert("autoEnabled".into(), json!(yahoo.get("autoEnabled") != Some(&json!(false))));
        for k in ["total", "checked", "updated", "cached", "deferred", "failed", "requests"] {
            yh.insert(k.into(), or_val(yahoo.get(k), json!(0)));
        }
        yh.insert("lastRun".into(), or_val(yahoo.get("lastRun"), Value::Null));
        yh.insert("lastComplete".into(), or_val(yahoo.get("lastComplete"), Value::Null));
        let last = self.last.lock().unwrap().clone();
        let scan = match *self.scan.lock().unwrap() {
            Some((done, total)) => json!({"running": true, "done": done, "total": total}),
            None => json!({"running": false, "done": or_val(last.as_ref().and_then(|l| l.get("rows")).and_then(|r| r.as_array()).map(|a| json!(a.len())).as_ref(), json!(0)), "total": self.sp500.len()}),
        };
        let mut out = Map::new();
        out.insert("at".into(), num(now_ms()));
        out.insert("auto".into(), Value::Object(auto));
        put_opt(&mut out, "providers", c.get("providers"));
        put_opt(&mut out, "paths", c.get("paths"));
        out.insert("queues".into(), json!({"toss": toss, "alpaca": alp, "yahoo": yh}));
        out.insert("activity".into(), Value::Array(self.activity.lock().unwrap().values().cloned().collect()));
        out.insert("scan".into(), scan);
        out.insert("inspection".into(), last.unwrap_or(Value::Null));
        Value::Object(out)
    }
}

pub fn register(r: &mut crate::ipc::Router, ctx: &std::sync::Arc<crate::ipc::Ctx>) {
    if !super::ui_common::harness(ctx) {
        return;
    }
    let d = std::sync::Arc::new(Diagnostics::new(&ctx.root));
    r.handle("__s10ui:diag", move |c| {
        let d = d.clone();
        async move {
            let f = c.arg(0).as_str().unwrap_or("").to_string();
            let raw = c.args.get(1).cloned().unwrap_or_else(crate::ipc::undef);
            let a = crate::ipc::unwrap(raw.clone());
            let r = match f.as_str() {
                "get" => Ok(d.overview(&a)),
                "report" => d.report_activity(if crate::ipc::is_undef(&raw) { None } else { Some(&a) }),
                "clean" => Ok(json!(clean(&a))),
                _ => Err("unknown".into()),
            };
            Ok(super::ui_common::envelope(r))
        }
    });
}
