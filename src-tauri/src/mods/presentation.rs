//! Port of `presentation.cjs` (channels `presentation:get`, `presentation:save`, event `presentation:changed` to every
//! window). Same `presentation-settings.json` bytes (compact `JSON.stringify`, JS key order) and the same preset
//! migrations (presetVersion 1..8) and chrome migration (`shelf_schema::migrate_chrome`).
//! `pub fn current()` / `pub fn save()` are for later Rust modules (window-manager `panel:detach`, agent-bridge).
//! The ticker check uses the ids of `market-widgets.cjs` CATALOG (literal ids below + `macro-world.json`, compiled in;
//! as in JS `!CATALOG[id]`, inherited Object.prototype names also pass).
//! Differences: a profile file holding a non-object (JS: `null` crashes startup, strings spread into index keys) is
//! treated as `{}`; non-array `panels` lists in old profiles fall back to the defaults; a `customTabs` element that is
//! `undefined` reports "of null" (the codec turns undefined array items into null); a non-plain object (Date, Map, ...)
//! given as `tabStyles` or as one tab's style is rejected (JS: read as an empty object).
use super::main_locale::l;
use super::shelf_schema as shelf;
use super::ui_common::{falsy, is_integer, js_stringify, js_trim, num, raw_has, write_atomic};
use crate::ipc::{Ctx, Router};
use crate::jsutil::{js_string, len16, slice16};
use serde_json::{json, Map, Value};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

type R<T> = Result<T, String>;

const BUILTINS: [&str; 22] = [
    "screenResults", "company", "watch", "order", "macro", "ai", "news", "account", "flow", "alerts", "objects", "data", "screener", "layers", "script",
    "backtest", "verdict", "coinflow", "social", "insight", "breadth", "compass",
];
const CATALOG_LITERAL: [&str; 34] = [
    "VIX", "GOLD", "SILVER", "COPPER", "OIL", "BRENT", "US5Y", "US10Y", "US30Y", "JP5Y", "JP10Y", "JP30Y", "KR5Y", "KR10Y", "KR30Y", "ES", "NQ", "RTY", "YM",
    "DXY", "USDKRW", "USDJPY", "US2Y", "US10Y2Y", "NATGAS", "BTC", "ETH", "SOL", "NDX", "XSP", "USDTWD", "MOVE", "TA35", "GB30Y",
];
const PROTO: [&str; 12] = [
    "constructor", "__proto__", "hasOwnProperty", "isPrototypeOf", "propertyIsEnumerable", "toLocaleString", "toString", "valueOf", "__defineGetter__",
    "__defineSetter__", "__lookupGetter__", "__lookupSetter__",
];

fn catalog_ids() -> &'static Vec<String> {
    static C: OnceLock<Vec<String>> = OnceLock::new();
    C.get_or_init(|| {
        let mut v: Vec<String> = CATALOG_LITERAL.iter().chain(PROTO.iter()).map(|s| s.to_string()).collect();
        if let Ok(w) = serde_json::from_str::<Value>(include_str!("../../../macro-world.json")) {
            for x in w["items"].as_array().cloned().unwrap_or_default() {
                if let Some(id) = x["id"].as_str() {
                    v.push(id.into());
                }
            }
        }
        v
    })
}
/// `!!CATALOG[id]` (property key = `String(id)`; objects never match).
pub fn ticker_known(id: &Value) -> bool {
    if id.is_object() {
        return false;
    }
    let k = js_string(id);
    catalog_ids().iter().any(|x| *x == k)
}

pub fn defaults() -> Map<String, Value> {
    json!({"version":1,"bottomTicker":true,"topTicker":true,"marquee":true,"tickers":["VIX","GOLD","SILVER","OIL","US10Y"],"panels":["watch","order","ai","news"],"panelOrder":["watch","order","ai","news"],"presetVersion":8,"customTabs":[],"split":{"enabled":false,"orientation":"vertical","child":"ai"}})
        .as_object()
        .cloned()
        .unwrap()
}

fn uniq(list: Vec<Value>) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for x in list {
        if !out.contains(&x) {
            out.push(x);
        }
    }
    out
}
fn list_or(v: Option<&Value>, d: &Value) -> Vec<Value> {
    match v {
        Some(Value::Array(a)) => a.clone(),
        Some(x) if !falsy(x) => d.as_array().cloned().unwrap_or_default(),
        _ => d.as_array().cloned().unwrap_or_default(),
    }
}

/// Startup: read the profile file and apply the preset migrations, then `{...DEFAULTS, ...saved, chrome}`.
pub fn load_state(file: &std::path::Path) -> Map<String, Value> {
    let mut saved: Map<String, Value> = penny_core::user_json::read_object(file).unwrap_or_default();
    let d = defaults();
    let mut ver = shelf::version_of(saved.get("presetVersion"), 0.0);
    if ver < 2.0 {
        let mut p = vec![json!("watch"), json!("order"), json!("ai"), json!("news")];
        p.extend(list_or(saved.get("panels"), &json!([])).into_iter().filter(|id| id.as_str().is_some_and(|s| s.starts_with("custom-"))));
        saved.insert("panels".into(), Value::Array(p.clone()));
        saved.insert("panelOrder".into(), Value::Array(p));
        saved.insert("presetVersion".into(), json!(2));
        ver = 2.0;
    }
    let step = |saved: &mut Map<String, Value>, f: &dyn Fn(Vec<Value>) -> Vec<Value>| {
        let p = f(list_or(saved.get("panels"), &d["panels"]));
        let o = f(list_or(saved.get("panelOrder"), &d["panelOrder"]));
        saved.insert("panels".into(), Value::Array(p));
        saved.insert("panelOrder".into(), Value::Array(o));
    };
    let add = |x: &'static str| move |mut v: Vec<Value>| {
        v.push(json!(x));
        v
    };
    if ver < 3.0 {
        step(&mut saved, &add("account"));
        saved.insert("presetVersion".into(), json!(3));
        ver = 3.0;
    }
    if ver < 4.0 {
        step(&mut saved, &|v| uniq(add("layers")(v)));
        saved.insert("presetVersion".into(), json!(4));
        ver = 4.0;
    }
    if ver < 5.0 {
        step(&mut saved, &|v| uniq(add("flow")(v)));
        saved.insert("presetVersion".into(), json!(5));
        ver = 5.0;
    }
    if ver < 6.0 {
        step(&mut saved, &uniq);
        saved.insert("presetVersion".into(), json!(6));
        ver = 6.0;
    }
    for (v, gone) in [(7.0, "campus"), (8.0, "objects")] {
        if ver < v {
            step(&mut saved, &|l: Vec<Value>| l.into_iter().filter(|x| x != gone).collect());
            if saved.get("split").and_then(|s| s.get("child")).is_some_and(|c| c == gone) {
                let mut s = saved["split"].as_object().cloned().unwrap_or_default();
                s.insert("enabled".into(), json!(false));
                s.insert("child".into(), json!("ai"));
                saved.insert("split".into(), Value::Object(s));
            }
            saved.insert("presetVersion".into(), json!(v as i64));
            ver = v;
        }
    }
    let mut state = d;
    for (k, v) in &saved {
        state.insert(k.clone(), v.clone());
    }
    state.insert("chrome".into(), shelf::migrate_chrome(saved.get("chrome")));
    state
}

fn allowed_of(tabs: &Value) -> Vec<String> {
    let mut a: Vec<String> = BUILTINS.iter().map(|s| s.to_string()).collect();
    for t in tabs.as_array().cloned().unwrap_or_default() {
        if let Some(id) = t.get("id").and_then(|i| i.as_str()) {
            a.push(id.into());
        }
    }
    a
}
fn allows(allowed: &[String], v: &Value) -> bool {
    v.as_str().is_some_and(|s| allowed.iter().any(|a| a == s))
}

/// `get()`: a copy with `panelAddable` filled in.
pub fn view(state: &Map<String, Value>) -> Value {
    let mut out = state.clone();
    if state.get("panelAddable").is_none_or(falsy) {
        out.insert("panelAddable".into(), Value::Array(allowed_of(&state["customTabs"]).into_iter().map(Value::String).collect()));
    }
    Value::Object(out)
}

fn re(p: &'static str, cell: &'static OnceLock<regex::Regex>) -> &'static regex::Regex {
    cell.get_or_init(|| regex::Regex::new(p).unwrap())
}

fn custom_tab(t: &Value) -> R<Value> {
    if t.is_null() {
        return Err("Cannot read properties of null (reading 'id')".into());
    }
    static ID: OnceLock<regex::Regex> = OnceLock::new();
    static SYM: OnceLock<regex::Regex> = OnceLock::new();
    static MODULE: OnceLock<regex::Regex> = OnceLock::new();
    let g = |k: &str| t.get(k).cloned();
    let id = g("id").unwrap_or(Value::Null);
    let id_s = if t.get("id").is_none() { "undefined".to_string() } else { js_string(&id) };
    let title = g("title");
    let content = g("content");
    let ok = re(r"^custom-[a-z0-9-]{1,60}$", &ID).is_match(&id_s)
        && title.as_ref().and_then(|x| x.as_str()).is_some_and(|s| !js_trim(s).is_empty())
        && content.as_ref().and_then(|x| x.as_str()).is_some_and(|s| len16(s) <= 12000);
    if !ok {
        return Err(l("ui.7889f50d9528"));
    }
    let raw_symbols: Vec<Value> = match g("symbols") {
        Some(Value::Array(a)) => a,
        Some(Value::String(s)) if !s.is_empty() => s.chars().map(|c| json!(c.to_string())).collect(),
        Some(x) if !falsy(&x) => return Err(format!("{} is not iterable", if x.is_object() { "object" } else { "value" })),
        _ => vec![],
    };
    let symbols = uniq(raw_symbols);
    if symbols.len() > 30 || symbols.iter().any(|s| !s.as_str().is_some_and(|s| re(r"^[A-Z0-9.\-]{1,20}$", &SYM).is_match(s))) {
        return Err(l("ui.d55a2d6aa6e6"));
    }
    let mut news = None;
    if let Some(n) = t.get("news") {
        let scope = n.get("scope").cloned().unwrap_or(Value::Null);
        let kw = n.get("keywords").and_then(|k| k.as_array());
        let limit = n.get("limit").cloned().unwrap_or(Value::Null);
        let lf = limit.as_f64().unwrap_or(f64::NAN);
        let bad = !n.is_object()
            || !scope.as_str().is_some_and(|s| ["mixed", "urgent", "global", "korea"].contains(&s))
            || kw.is_none_or(|k| {
                k.len() > 10
                    || k.iter().any(|x| match x.as_str() {
                        Some(s) => js_trim(s).is_empty() || len16(s) > 20 || s.chars().any(|c| (c as u32) < 0x20),
                        None => true,
                    })
            })
            || !is_integer(&limit)
            || lf < 3.0
            || lf > 30.0;
        if bad {
            return Err(l("ui.e3db2c9727de"));
        }
        let mut m = Map::new();
        m.insert("scope".into(), scope);
        m.insert("keywords".into(), Value::Array(kw.unwrap().iter().map(|k| json!(js_trim(k.as_str().unwrap()))).collect()));
        m.insert("limit".into(), num(lf));
        if let Some(label) = n.get("label").and_then(|x| x.as_str()).map(js_trim).filter(|s| !s.is_empty()) {
            m.insert("label".into(), json!(slice16(label, 40)));
        }
        news = Some(Value::Object(m));
    }
    let mut out = Map::new();
    out.insert("id".into(), id);
    out.insert("title".into(), json!(slice16(js_trim(title.unwrap().as_str().unwrap()), 20)));
    out.insert("content".into(), content.unwrap());
    out.insert("symbols".into(), Value::Array(symbols));
    if let Some(n) = news {
        out.insert("news".into(), n);
    }
    if let Some(m) = t.get("module").and_then(|x| x.as_str()).filter(|m| re(r"^[a-z0-9][a-z0-9-]{1,48}$", &MODULE).is_match(m)) {
        out.insert("module".into(), json!(m));
    }
    static ADDON: OnceLock<regex::Regex> = OnceLock::new(); // "<add-on id>.<panel id>" (mods/addons.rs)
    if let Some(a) = t.get("addon").and_then(|x| x.as_str()).filter(|a| re(r"^[a-z0-9-]{2,32}\.[a-z0-9-]{2,16}$", &ADDON).is_match(a)) {
        out.insert("addon".into(), json!(a));
    }
    Ok(Value::Object(out))
}

fn str_list_ok(v: Option<&Value>, max_len: usize) -> bool {
    v.and_then(|x| x.as_array()).is_some_and(|a| a.len() <= max_len && a.iter().all(|x| x.as_str().is_some_and(|s| len16(s) <= 100)))
}

/// The tagged argument as an object (`$o`-wrapped objects unwrapped); None for undefined and other tags.
fn tag_obj(v: &Value) -> Option<&Map<String, Value>> {
    let o = v.as_object()?;
    if o.len() == 1 {
        if let Some(Value::Object(inner)) = o.get("$o") {
            return Some(inner);
        }
        if crate::ipc::is_undef(v) {
            return None;
        }
    }
    Some(o)
}
fn raw_obj_of(raw: &Value) -> Option<&Map<String, Value>> {
    if crate::ipc::is_undef(raw) {
        return None;
    }
    tag_obj(raw)
}

/// `save(patch)` minus the file write: the next state. `raw` = the argument still tagged (key presence).
pub fn next_state(state: &Map<String, Value>, raw: &Value, patch: &Value) -> R<Map<String, Value>> {
    if crate::ipc::is_undef(raw) || !(patch.is_object() || patch.is_array()) {
        let shown = if crate::ipc::is_undef(raw) { "undefined".to_string() } else { js_string(patch) };
        return Err(format!("Cannot use 'in' operator to search for 'chrome' in {shown}"));
    }
    let has = |k: &str| raw_has(raw, k);
    let pg = |k: &str| patch.get(k).cloned().unwrap_or(Value::Null);
    let mut next = state.clone();
    if has("chrome") {
        let v = pg("chrome");
        let vo = v.as_object();
        let ok = vo.is_some_and(|o| {
            o.get("leftTop").is_some_and(|x| x.is_boolean())
                && o.get("rightOff").is_some_and(|x| x.is_boolean())
                && str_list_ok(o.get("leftHidden"), 100)
                && str_list_ok(o.get("rightHidden"), 100)
        });
        if !ok {
            return Err(l("ui.7636bdc7a90a"));
        }
        let o = vo.unwrap();
        if let Some(q) = o.get("quickActions") {
            if !q.as_array().is_some_and(|a| a.len() <= 24 && a.iter().all(|x| x.as_str().is_some_and(|s| len16(s) <= 100))) {
                return Err(l("ui.cd305403db4d"));
            }
        }
        let old = state.get("chrome").and_then(|c| c.as_object()).cloned().unwrap_or_default();
        let mut c = old.clone();
        let qa = match o.get("quickActions") {
            Some(q) if !falsy(q) => q.clone(),
            _ => old.get("quickActions").filter(|x| !falsy(x)).cloned().unwrap_or(json!([])),
        };
        c.insert("quickActions".into(), qa);
        for k in ["leftTop", "rightOff", "leftHidden", "rightHidden"] {
            c.insert(k.into(), o[k].clone());
        }
        if let Some(s) = o.get("shelves") {
            c.insert("shelves".into(), Value::Object(shelf::validate_shelves(&shelf::drop_unknown(s))?));
            c.insert("shelfVersion".into(), json!(shelf::SHELF_VERSION));
        }
        if let Some(lc) = o.get("leftClassic") {
            if !lc.is_boolean() {
                return Err(l("ui.1b4e1c0f56f9"));
            }
            c.insert("leftClassic".into(), lc.clone());
        }
        if let Some(sv) = o.get("shelfVisible") {
            c.insert("shelfVisible".into(), shelf::validate_visible(Some(sv))?);
        }
        if let Some(sl) = o.get("shelfLabels") {
            c.insert("shelfLabels".into(), shelf::validate_labels(Some(sl))?);
        }
        next.insert("chrome".into(), Value::Object(c));
    }
    if has("customTabs") {
        let Some(tabs) = pg("customTabs").as_array().filter(|a| a.len() <= 12).cloned() else { return Err(l("ui.c2891484091e")) };
        let list = tabs.iter().map(custom_tab).collect::<R<Vec<Value>>>()?;
        let ids: Vec<Value> = list.iter().map(|t| t["id"].clone()).collect();
        if uniq(ids.clone()).len() != ids.len() {
            return Err(l("ui.32fb75f3cf15"));
        }
        next.insert("customTabs".into(), Value::Array(list));
    }
    let allowed = allowed_of(&next["customTabs"]);
    if has("split") {
        let v = pg("split");
        let ok = v.get("enabled").is_some_and(|x| x.is_boolean()) && v.get("orientation").is_some_and(|x| x == "vertical") && allows(&allowed, v.get("child").unwrap_or(&Value::Null));
        if !ok {
            return Err(l("ui.2534dfd475e5"));
        }
        next.insert("split".into(), json!({"enabled": v["enabled"], "orientation": v["orientation"], "child": v["child"]}));
    }
    if !allows(&allowed, next.get("split").and_then(|s| s.get("child")).unwrap_or(&Value::Null)) {
        let mut s = next.get("split").and_then(|s| s.as_object()).cloned().unwrap_or_default();
        s.insert("enabled".into(), json!(false));
        s.insert("child".into(), json!("ai"));
        next.insert("split".into(), Value::Object(s));
    }
    for k in ["bottomTicker", "topTicker", "marquee"] {
        if has(k) {
            let v = pg(k);
            if !v.is_boolean() {
                return Err(l("ui.78f12ac25cff"));
            }
            next.insert(k.into(), v);
        }
    }
    for k in ["panels", "panelOrder", "panelAddable"] {
        if has(k) {
            let Some(a) = pg(k).as_array().filter(|a| a.iter().all(|v| allows(&allowed, v))).cloned() else { return Err(l("ui.7fec072d6cb9")) };
            next.insert(k.into(), Value::Array(uniq(a)));
        }
    }
    let addable: Option<Vec<Value>> = next.get("panelAddable").filter(|v| !falsy(v)).and_then(|v| v.as_array().cloned());
    let panels: Vec<Value> = list_or(next.get("panels"), &json!([]))
        .into_iter()
        .filter(|id| allows(&allowed, id) && addable.as_ref().map_or(true, |a| a.contains(id)))
        .collect();
    next.insert("panels".into(), Value::Array(panels));
    if let Some(a) = addable {
        next.insert("panelAddable".into(), Value::Array(a.into_iter().filter(|id| allows(&allowed, id)).collect()));
    }
    let order: Vec<Value> = list_or(next.get("panelOrder"), &json!([])).into_iter().filter(|id| allows(&allowed, id)).collect();
    next.insert("panelOrder".into(), Value::Array(order));
    if has("tickers") {
        let Some(a) = pg("tickers").as_array().filter(|a| a.len() <= 40 && a.iter().all(ticker_known)).cloned() else { return Err(l("ui.78da31aee09c")) };
        next.insert("tickers".into(), Value::Array(uniq(a)));
    }
    // 4.0.0: per-tab look (same ids and checks as a toolbar icon style); a closed or removed tab takes its look with it
    if has("tabStyles") {
        let v = pg("tabStyles");
        // keys as JS sees them (an `undefined` value still counts as a key; the untagged patch drops it)
        let keys: Option<Vec<String>> = raw_obj_of(raw).and_then(|o| o.get("tabStyles")).and_then(tag_obj).filter(|_| v.is_object()).map(|o| o.keys().cloned().collect());
        let Some(keys) = keys.filter(|k| k.len() <= 64 && k.iter().all(|k| allowed.iter().any(|a| a == k))) else { return Err(l("ui.7fec072d6cb9")) };
        let mut out = Map::new();
        for k in keys {
            if let Some(s) = shelf::validate_style(v.get(&k))? {
                out.insert(k, s);
            }
        }
        next.insert("tabStyles".into(), Value::Object(out));
    }
    if let Some(ts) = next.get("tabStyles").cloned() {
        let shown = next.get("panels").and_then(|p| p.as_array()).cloned().unwrap_or_default();
        let out: Map<String, Value> = ts.as_object().map(|o| o.iter().filter(|(k, _)| shown.iter().any(|p| p == k.as_str())).map(|(k, x)| (k.clone(), x.clone())).collect()).unwrap_or_default();
        if out.is_empty() {
            next.shift_remove("tabStyles");
        } else {
            next.insert("tabStyles".into(), Value::Object(out));
        }
    }
    Ok(next)
}

pub struct Presentation {
    file: PathBuf,
    state: Mutex<Map<String, Value>>,
}
static INSTANCE: OnceLock<Arc<Presentation>> = OnceLock::new();

impl Presentation {
    pub fn new(user_data: &std::path::Path) -> Presentation {
        let file = user_data.join("presentation-settings.json");
        let state = load_state(&file);
        Presentation { file, state: Mutex::new(state) }
    }
    pub fn get(&self) -> Value {
        view(&self.state.lock().unwrap())
    }
    /// Validates, writes the file, notifies every window, returns `get()`.
    pub fn save(&self, ctx: &Ctx, raw: &Value, patch: &Value) -> R<Value> {
        let mut g = self.state.lock().unwrap();
        let next = next_state(&g, raw, patch)?;
        write_atomic(&self.file, ".tmp", &js_stringify(&Value::Object(next.clone())))?;
        *g = next;
        let v = view(&g);
        drop(g);
        ctx.emit_all("presentation:changed", vec![crate::ipc::wrap(v.clone())]);
        Ok(v)
    }
}

/// `app.openalgoPresentation.get()` for other Rust modules (None before register).
pub fn current() -> Option<Value> {
    INSTANCE.get().map(|p| p.get())
}
pub fn instance() -> Option<Arc<Presentation>> {
    INSTANCE.get().cloned()
}

pub fn register(r: &mut Router, ctx: &Arc<Ctx>) {
    let p = INSTANCE.get_or_init(|| Arc::new(Presentation::new(&ctx.user_data))).clone();
    let p1 = p.clone();
    r.handle("presentation:get", move |_c| {
        let p = p1.clone();
        async move { Ok(json!({"ok": true, "data": crate::ipc::wrap(p.get())})) }
    });
    r.handle("presentation:save", move |c| {
        let p = p.clone();
        async move {
            let raw = c.args.first().cloned().unwrap_or_else(crate::ipc::undef);
            let patch = crate::ipc::unwrap(raw.clone());
            Ok(super::ui_common::envelope(p.save(&c.ctx, &raw, &patch)))
        }
    });
    if super::ui_common::harness(ctx) {
        // pure shelf-schema functions for the contract test
        r.handle("__s10ui:shelf", |c| async move {
            let f = c.arg(0).as_str().unwrap_or("").to_string();
            let raw = c.args.get(1).cloned().unwrap_or_else(crate::ipc::undef);
            let v = crate::ipc::unwrap(raw.clone());
            let opt = if crate::ipc::is_undef(&raw) { None } else { Some(&v) };
            let r: R<Value> = match f.as_str() {
                "defaultShelves" => Ok(Value::Object(shelf::default_shelves())),
                "migrateChrome" => Ok(shelf::migrate_chrome(opt)),
                "validateShelves" => shelf::validate_shelves(&v).map(Value::Object),
                "validateVisible" => shelf::validate_visible(opt),
                "validateLabels" => shelf::validate_labels(opt),
                "dedupeShelves" => Ok(shelf::dedupe_shelves(&v)),
                _ => Err("unknown".into()),
            };
            Ok(super::ui_common::envelope(r))
        });
    }
}
