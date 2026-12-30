//! Port of `extension-schema.cjs` (validateExtension, constants) and of the validation half of `renderer/formula.mjs`
//! (`validate(node,'bool')`, used for `contributes.screens[].when`). No channels of its own.
//! Same error list (order, paths, messages, `allowed`), same summary. JS quirks kept on purpose:
//! - `x in CALLS` / `x in PERMISSIONS` / `x in INDICATORS` also accept Object.prototype names (`toString`...); an action
//!   whose `call` is such a name and that has `args` makes the JS throw `CALLS[a.call].includes is not a function`.
//! - `new Set(m.permissions)` throws for a number / true / object (`... is not iterable ...`), same texts here.
//! - formula messages are Korean always (renderer i18n has no localStorage in Node).
//! The result is codec-ready: user values inside the summary are already `ipc::wrap`ped and errors whose JS `allowed`
//! is undefined carry the codec `undefined` tag, so the result itself must not go through `ipc::wrap` again.
//! Known difference: a permission named like an Object.prototype member (`toString`) is rejected here (JS would put a
//! function into the summary, which Electron cannot send).
use super::ext_common::{catalog_icons, is_int, is_obj, js_in, js_key, js_str, keys_of, ko, trim, truthy};
use crate::ipc::wrap;
use crate::jsutil::{js_num, js_string, len16};
use serde_json::{json, Value};

pub const FORMAT: &str = "penny-extension/1";
pub const PERMISSIONS: [(&str, &str); 5] = [
    ("panel.add", "서브탭(패널)을 추가합니다"),
    ("menu.add", "메뉴/버튼을 추가합니다"),
    ("screener.add", "스크리너 조건을 추가합니다"),
    ("chart.read", "현재 차트의 종목·봉 데이터를 읽습니다"),
    ("chart.control", "차트를 열고 주기·지표를 바꿉니다"),
];
pub const TARGETS: [&str; 6] = ["side-tabs", "top-shelf", "left-shelf", "right-shelf", "symbol-list", "flag-filter"];
pub const ACCENTS: [&str; 9] = ["blue", "red", "green", "yellow", "orange", "purple", "cyan", "pink", "white"];
const WEIGHTS: [&str; 2] = ["normal", "bold"];
const SIZES: [&str; 3] = ["s", "m", "l"];
const DENSITY: [&str; 3] = ["compact", "normal", "roomy"];
pub const CALLS: [(&str, &[&str]); 5] = [
    ("open_chart", &["symbol", "interval"]),
    ("set_interval", &["interval"]),
    ("add_indicator", &["indicatorId", "settings"]),
    ("open_ui", &["target"]),
    ("highlight_ui", &["target", "message"]),
];

type E = Vec<Value>;

fn re(p: &str) -> regex::Regex {
    regex::Regex::new(p).unwrap()
}
fn slug_ok(v: Option<&Value>) -> bool {
    // slug.test(v||'')
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let s = if truthy(v) { js_str(v) } else { String::new() };
    RE.get_or_init(|| re(r"^[a-z0-9][a-z0-9._-]{1,59}$")).is_match(&s)
}
fn text(v: Option<&Value>, max: usize) -> bool {
    matches!(v, Some(Value::String(s)) if !trim(s).is_empty() && len16(s) <= max)
}
fn strs(a: &[&str]) -> Value {
    Value::Array(a.iter().map(|s| json!(s)).collect())
}
fn push(e: &mut E, path: String, message: &str) {
    e.push(json!({"path": path, "message": message}));
}
fn push_a(e: &mut E, path: String, message: &str, allowed: Value) {
    e.push(json!({"path": path, "message": message, "allowed": allowed}));
}
fn no_extra(o: &Value, keys: &[&str], p: &str, e: &mut E) {
    for k in keys_of(o) {
        if !keys.contains(&k.as_str()) {
            push_a(e, format!("{p}.{k}"), "허용되지 않는 항목입니다.", strs(keys));
        }
    }
}
fn s_in(v: Option<&Value>, list: &[&str]) -> bool {
    v.and_then(|x| x.as_str()).is_some_and(|s| list.contains(&s))
}
fn icon_ok(v: Option<&Value>) -> bool {
    v.and_then(|x| x.as_str()).is_some_and(|s| s == "auto" || catalog_icons().iter().any(|i| i == s))
}
fn icons_allowed() -> Value {
    let mut v = vec![json!("auto")];
    v.extend(catalog_icons().iter().map(|s| json!(s)));
    Value::Array(v)
}

fn validate_design(d: Option<&Value>, p: &str, e: &mut E) {
    let Some(d) = d else { return };
    if !d.is_object() {
        push(e, p.into(), "design 은 객체여야 합니다.");
        return;
    }
    no_extra(d, &["icon", "accent", "weight", "size", "emphasis", "density", "layout", "title"], p, e);
    if d.get("icon").is_some() && !icon_ok(d.get("icon")) {
        push_a(e, format!("{p}.icon"), "알 수 없는 아이콘", icons_allowed());
    }
    if d.get("accent").is_some() && !s_in(d.get("accent"), &ACCENTS) {
        push_a(e, format!("{p}.accent"), "알 수 없는 색", strs(&ACCENTS));
    }
    if d.get("weight").is_some() && !s_in(d.get("weight"), &WEIGHTS) {
        push_a(e, format!("{p}.weight"), "알 수 없는 굵기", strs(&WEIGHTS));
    }
    if d.get("size").is_some() && !s_in(d.get("size"), &SIZES) {
        push_a(e, format!("{p}.size"), "알 수 없는 크기", strs(&SIZES));
    }
    if d.get("emphasis").is_some_and(|x| !x.is_boolean()) {
        push(e, format!("{p}.emphasis"), "true/false");
    }
    if d.get("density").is_some() && !s_in(d.get("density"), &DENSITY) {
        push_a(e, format!("{p}.density"), "알 수 없는 밀도", strs(&DENSITY));
    }
    if let Some(l) = d.get("layout") {
        if !l.is_object() {
            push(e, format!("{p}.layout"), "객체여야 합니다.");
        } else {
            no_extra(l, &["type", "ratio", "position"], &format!("{p}.layout"), e);
            if l.get("ratio").is_some_and(|r| !r.as_f64().is_some_and(|f| (0.15..=0.7).contains(&f))) {
                push(e, format!("{p}.layout.ratio"), "0.15 ~ 0.7");
            }
            if l.get("position").is_some() && !s_in(l.get("position"), &["main", "child"]) {
                push(e, format!("{p}.layout.position"), "main | child");
            }
            if l.get("type").is_some() && !s_in(l.get("type"), &["single", "split"]) {
                push(e, format!("{p}.layout.type"), "single | split");
            }
        }
    }
    if let Some(t) = d.get("title") {
        if !t.is_object() {
            push(e, format!("{p}.title"), "객체여야 합니다.");
        } else {
            no_extra(t, &["show", "align"], &format!("{p}.title"), e);
            if t.get("align").is_some() && !s_in(t.get("align"), &["left", "center"]) {
                push(e, format!("{p}.title.align"), "left | center");
            }
        }
    }
}

fn validate_component(c: &Value, p: &str, e: &mut E) {
    let ty = c.get("type").and_then(|t| t.as_str());
    let Some(ty) = ty.filter(|_| c.is_object()) else {
        push(e, p.into(), "{type:...} 형태여야 합니다.");
        return;
    };
    match ty {
        "text" => {
            no_extra(c, &["type", "text"], p, e);
            if !text(c.get("text"), 2000) {
                push(e, format!("{p}.text"), "1~2000자");
            }
        }
        "stat" => {
            no_extra(c, &["type", "label", "value"], p, e);
            if !text(c.get("label"), 40) {
                push(e, format!("{p}.label"), "1~40자");
            }
            let v = c.get("value");
            if !matches!(v, Some(Value::String(_)) | Some(Value::Number(_))) || len16(&js_str(v)) > 60 {
                push(e, format!("{p}.value"), "60자 이하 문자/숫자");
            }
        }
        "symbols" => {
            no_extra(c, &["type", "symbols"], p, e);
            static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
            let r = RE.get_or_init(|| re(r"^[A-Za-z0-9._:-]{1,20}$"));
            let bad = match c.get("symbols") {
                Some(Value::Array(a)) => a.is_empty() || a.len() > 100 || a.iter().any(|s| !s.as_str().is_some_and(|s| r.is_match(s))),
                _ => true,
            };
            if bad {
                push(e, format!("{p}.symbols"), "종목 코드 1~100개");
            }
        }
        "news" => {
            no_extra(c, &["type", "label", "scope", "keywords", "limit"], p, e);
            if c.get("label").is_some() && !text(c.get("label"), 40) {
                push(e, format!("{p}.label"), "1~40자");
            }
            let scopes = ["mixed", "urgent", "global", "korea"];
            let scope_ok = if truthy(c.get("scope")) { s_in(c.get("scope"), &scopes) } else { true };
            if !scope_ok {
                push_a(e, format!("{p}.scope"), "뉴스 범위", strs(&scopes));
            }
            if let Some(k) = c.get("keywords") {
                let bad = match k {
                    Value::Array(a) => {
                        a.len() > 10
                            || a.iter().any(|k| match k.as_str() {
                                Some(s) => trim(s).is_empty() || len16(s) > 20 || s.chars().any(|ch| (ch as u32) < 0x20),
                                None => true,
                            })
                    }
                    _ => true,
                };
                if bad {
                    push(e, format!("{p}.keywords"), "키워드 최대 10개, 각 1~20자");
                }
            }
            if c.get("limit").is_some() && !is_int(c.get("limit")).is_some_and(|f| (3.0..=30.0).contains(&f)) {
                push(e, format!("{p}.limit"), "3~30 정수");
            }
        }
        _ => push_a(e, format!("{p}.type"), "알 수 없는 구성요소", strs(&["text", "stat", "symbols", "news"])),
    }
}

fn call_keys() -> Vec<&'static str> {
    CALLS.iter().map(|c| c.0).collect()
}

fn validate_action(a: &Value, p: &str, e: &mut E) -> Result<(), String> {
    if !a.is_object() {
        push(e, p.into(), "객체여야 합니다.");
        return Ok(());
    }
    no_extra(a, &["id", "call", "args"], p, e);
    if !slug_ok(a.get("id")) {
        push(e, format!("{p}.id"), "소문자·숫자·.-_ 2~60자");
    }
    let ks = call_keys();
    if !js_in(a.get("call"), &ks) {
        push_a(e, format!("{p}.call"), "허용되지 않는 기능입니다. 주문·계좌 기능은 확장에서 쓸 수 없습니다.", strs(&ks));
    } else if let Some(args) = a.get("args") {
        if !args.is_object() {
            push(e, format!("{p}.args"), "객체여야 합니다.");
        } else {
            let key = js_key(a.get("call"));
            for k in keys_of(args) {
                let Some((_, allowed)) = CALLS.iter().find(|c| c.0 == key) else {
                    return Err("CALLS[a.call].includes is not a function".into());
                };
                if !allowed.contains(&k.as_str()) {
                    push_a(e, format!("{p}.args.{k}"), "허용되지 않는 인자", strs(allowed));
                }
            }
        }
    }
    Ok(())
}

/// `new Set(m?.permissions||[])` as the list of members (throws like V8 for non-iterables).
fn perm_set(m: Option<&Value>) -> Result<Vec<Value>, String> {
    let v = match m {
        Some(Value::Object(o)) => o.get("permissions"),
        _ => None,
    };
    if !truthy(v) {
        return Ok(vec![]);
    }
    let not_iter = |what: String| format!("{what} is not iterable (cannot read property Symbol(Symbol.iterator))");
    match v.unwrap() {
        Value::Array(a) => Ok(a.clone()),
        Value::String(s) => Ok(s.chars().map(|c| json!(c.to_string())).collect()),
        Value::Number(n) => Err(not_iter(format!("number {}", js_num(n.as_f64().unwrap_or(0.0))))),
        Value::Bool(_) => Err(not_iter("boolean true".into())),
        _ => Err(not_iter("object".into())),
    }
}

/// SameValueZero membership for values that came from JSON (objects/arrays are never equal to another one).
fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::String(x), Value::String(y)) => x == y,
        (Value::Number(x), Value::Number(y)) => x.as_f64() == y.as_f64(),
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Null, Value::Null) => true,
        _ => false,
    }
}

/// `validateExtension(obj)` -> `{ok, errors, summary}`; Err = the JS function threw (message).
pub fn validate_extension(obj: Option<&Value>) -> Result<Value, String> {
    let mut e: E = Vec::new();
    let mut summary = serde_json::Map::new();
    summary.insert("adds".into(), json!([]));
    let Some(obj) = obj.filter(|o| o.is_object()) else {
        return Ok(json!({"ok": false, "errors": [{"path": "$", "message": "JSON 객체여야 합니다."}], "summary": summary}));
    };
    no_extra(obj, &["format", "manifest", "contributes"], "$", &mut e);
    if obj.get("format").and_then(|f| f.as_str()) != Some(FORMAT) {
        push(&mut e, "$.format".into(), &format!("format 은 \"{FORMAT}\" 이어야 합니다."));
    }
    let m = obj.get("manifest");
    let perm_keys: Vec<&str> = PERMISSIONS.iter().map(|p| p.0).collect();
    if !is_obj(m) {
        push(&mut e, "$.manifest".into(), "manifest 가 필요합니다.");
    } else {
        let mv = m.unwrap();
        no_extra(mv, &["id", "name", "version", "author", "description", "permissions"], "$.manifest", &mut e);
        if !slug_ok(mv.get("id")) {
            push(&mut e, "$.manifest.id".into(), "소문자·숫자·.-_ 2~60자");
        }
        if !text(mv.get("name"), 40) {
            push(&mut e, "$.manifest.name".into(), "1~40자");
        }
        static VER: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
        let ver = if truthy(mv.get("version")) { js_str(mv.get("version")) } else { String::new() };
        if !VER.get_or_init(|| re(r"^\d{1,4}\.\d{1,4}\.\d{1,4}$")).is_match(&ver) || !ver.is_ascii() {
            push(&mut e, "$.manifest.version".into(), "예: 1.0.0");
        }
        if mv.get("author").is_some() && !text(mv.get("author"), 60) {
            push(&mut e, "$.manifest.author".into(), "1~60자");
        }
        if mv.get("description").is_some() && !text(mv.get("description"), 300) {
            push(&mut e, "$.manifest.description".into(), "1~300자");
        }
        let perms_ok = match mv.get("permissions") {
            Some(Value::Array(a)) => {
                let all_known = a.iter().all(|p| perm_keys.contains(&js_string(p).as_str()));
                let strs_: Vec<&str> = a.iter().filter_map(|p| p.as_str()).collect();
                let dup = strs_.iter().enumerate().any(|(i, s)| strs_[..i].contains(s));
                all_known && !dup
            }
            _ => false,
        };
        if !perms_ok {
            push_a(&mut e, "$.manifest.permissions".into(), "허용 권한 목록에서만 선택", strs(&perm_keys));
        } else {
            // user values go out codec-ready (wrapped), absent ones as the `undefined` tag
            let raw = |k: &str| mv.get(k).cloned().map(wrap).unwrap_or_else(crate::ipc::undef);
            summary.insert("id".into(), raw("id"));
            summary.insert("name".into(), raw("name"));
            summary.insert("version".into(), raw("version"));
            summary.insert("author".into(), if truthy(mv.get("author")) { raw("author") } else { json!("") });
            summary.insert("description".into(), if truthy(mv.get("description")) { raw("description") } else { json!("") });
            let list: Vec<Value> = mv["permissions"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| {
                    let k = js_string(p);
                    let label = PERMISSIONS.iter().find(|x| x.0 == k).map(|x| x.1).unwrap_or("");
                    json!({"id": wrap(p.clone()), "label": label})
                })
                .collect();
            summary.insert("permissions".into(), Value::Array(list));
        }
    }
    let c = obj.get("contributes");
    let perms = perm_set(m)?;
    let mut adds: Vec<String> = Vec::new();
    if !is_obj(c) {
        push(&mut e, "$.contributes".into(), "contributes 가 필요합니다.");
    } else {
        let c = c.unwrap();
        no_extra(c, &["menus", "panels", "screens", "actions"], "$.contributes", &mut e);
        let need = |perm: &str, what: &str, e: &mut E| {
            if !perms.iter().any(|p| p.as_str() == Some(perm)) {
                push(e, "$.manifest.permissions".into(), &format!("{what} 에는 \"{perm}\" 권한이 필요합니다."));
            }
        };
        let mut action_ids: Vec<Option<Value>> = Vec::new();
        if let Some(actions) = c.get("actions") {
            match actions.as_array().filter(|a| a.len() <= 50) {
                None => push(&mut e, "$.contributes.actions".into(), "배열(최대 50)"),
                Some(a) => {
                    need("chart.control", "actions", &mut e);
                    for (i, x) in a.iter().enumerate() {
                        validate_action(x, &format!("$.contributes.actions[{i}]"), &mut e)?;
                        action_ids.push(if x.is_object() { x.get("id").cloned() } else { None });
                    }
                }
            }
        }
        if let Some(menus) = c.get("menus") {
            match menus.as_array().filter(|a| a.len() <= 20) {
                None => push(&mut e, "$.contributes.menus".into(), "배열(최대 20)"),
                Some(a) => {
                    need("menu.add", "menus", &mut e);
                    for (i, x) in a.iter().enumerate() {
                        let p = format!("$.contributes.menus[{i}]");
                        if !x.is_object() {
                            push(&mut e, p, "객체여야 합니다.");
                            continue;
                        }
                        no_extra(x, &["target", "label", "icon", "action", "design"], &p, &mut e);
                        if !s_in(x.get("target"), &TARGETS) {
                            push_a(&mut e, format!("{p}.target"), "붙일 수 없는 위치", strs(&TARGETS));
                        }
                        if !text(x.get("label"), 30) {
                            push(&mut e, format!("{p}.label"), "1~30자");
                        }
                        if x.get("icon").is_some() && !icon_ok(x.get("icon")) {
                            push_a(&mut e, format!("{p}.icon"), "알 수 없는 아이콘", icons_allowed());
                        }
                        if let Some(act) = x.get("action") {
                            if !action_ids.iter().any(|id| id.as_ref().is_some_and(|id| same(id, act))) {
                                push(&mut e, format!("{p}.action"), "actions 에 없는 id");
                            }
                        }
                        validate_design(x.get("design"), &format!("{p}.design"), &mut e);
                        adds.push(format!("메뉴/버튼 \"{}\" → {}", js_str(x.get("label")), js_str(x.get("target"))));
                    }
                }
            }
        }
        if let Some(panels) = c.get("panels") {
            match panels.as_array().filter(|a| a.len() <= 10) {
                None => push(&mut e, "$.contributes.panels".into(), "배열(최대 10)"),
                Some(a) => {
                    need("panel.add", "panels", &mut e);
                    for (i, x) in a.iter().enumerate() {
                        let p = format!("$.contributes.panels[{i}]");
                        if !x.is_object() {
                            push(&mut e, p, "객체여야 합니다.");
                            continue;
                        }
                        no_extra(x, &["id", "title", "design", "components"], &p, &mut e);
                        if !slug_ok(x.get("id")) {
                            push(&mut e, format!("{p}.id"), "소문자·숫자·.-_ 2~60자");
                        }
                        if !text(x.get("title"), 20) {
                            push(&mut e, format!("{p}.title"), "1~20자");
                        }
                        validate_design(x.get("design"), &format!("{p}.design"), &mut e);
                        match x.get("components").and_then(|c| c.as_array()).filter(|a| (1..=50).contains(&a.len())) {
                            None => push(&mut e, format!("{p}.components"), "구성요소 1~50개"),
                            Some(cs) => {
                                for (j, k) in cs.iter().enumerate() {
                                    validate_component(k, &format!("{p}.components[{j}]"), &mut e);
                                }
                            }
                        }
                        adds.push(format!("서브탭 \"{}\"", js_str(x.get("title"))));
                    }
                }
            }
        }
        if let Some(screens) = c.get("screens") {
            match screens.as_array().filter(|a| a.len() <= 20) {
                None => push(&mut e, "$.contributes.screens".into(), "배열(최대 20)"),
                Some(a) => {
                    need("screener.add", "screens", &mut e);
                    for (i, x) in a.iter().enumerate() {
                        let p = format!("$.contributes.screens[{i}]");
                        if !x.is_object() {
                            push(&mut e, p, "객체여야 합니다.");
                            continue;
                        }
                        no_extra(x, &["id", "name", "when"], &p, &mut e);
                        if !slug_ok(x.get("id")) {
                            push(&mut e, format!("{p}.id"), "소문자·숫자·.-_ 2~60자");
                        }
                        if !text(x.get("name"), 40) {
                            push(&mut e, format!("{p}.name"), "1~40자");
                        }
                        for err in formula_validate(x.get("when"), "bool") {
                            let ep = err["path"].as_str().unwrap_or("");
                            e.push(json!({"path": format!("{p}.when{}", &ep[1..]), "message": err["message"], "allowed": err.get("allowed").cloned().unwrap_or_else(crate::ipc::undef)}));
                        }
                        adds.push(format!("스크리너 조건 \"{}\"", js_str(x.get("name"))));
                    }
                }
            }
        }
    }
    let mut uniq: Vec<String> = Vec::new();
    for a in adds {
        if !uniq.contains(&a) {
            uniq.push(a);
        }
    }
    summary.insert("adds".into(), json!(uniq));
    let ok = e.is_empty();
    e.truncate(25);
    Ok(json!({"ok": ok, "errors": e, "summary": Value::Object(summary)}))
}

// ---- renderer/formula.mjs validate ----
const FIELDS: [&str; 8] = ["open", "high", "low", "close", "volume", "hl2", "hlc3", "ohlc4"];
const INDICATORS: [&str; 12] = ["sma", "ema", "rsi", "stdev", "highest", "lowest", "roc", "atr", "bbUpper", "bbLower", "macd", "macdSignal"];
const FUNCTIONS: [&str; 5] = ["avg", "max", "min", "sum", "change"];
const COMPARE: [&str; 6] = [">", "<", ">=", "<=", "==", "!="];
const CROSS: [&str; 2] = ["crossAbove", "crossBelow"];
const LOGIC: [&str; 2] = ["and", "or"];
const MATH: [&str; 4] = ["+", "-", "*", "/"];
const EVENTS: [&str; 2] = ["consecutive", "within"];
const L_DEPTH: usize = 12;
const L_NODES: usize = 200;
const L_PERIOD: f64 = 1000.0;
const L_BARS: f64 = 1000.0;

struct F {
    errs: Vec<Value>,
    count: usize,
}

impl F {
    fn err(&mut self, path: String, message: String) {
        self.errs.push(json!({"path": path, "message": message}));
    }
    fn err_a(&mut self, path: String, message: String, allowed: &[&str]) {
        self.errs.push(json!({"path": path, "message": message, "allowed": strs(allowed)}));
    }
    fn only(&mut self, n: &Value, keys: &[&str], path: &str) {
        for k in keys_of(n) {
            if !keys.contains(&k.as_str()) {
                self.err_a(format!("{path}.{k}"), ko("ui.47839fceeab1"), keys);
            }
        }
    }
    fn int(v: Option<&Value>, max: f64) -> bool {
        is_int(v).is_some_and(|f| f >= 1.0 && f <= max)
    }
    fn back_bad(v: Option<&Value>) -> bool {
        v.is_some() && !is_int(v).is_some_and(|f| (0.0..=L_BARS).contains(&f))
    }
    fn value(&mut self, n: Option<&Value>, path: &str, depth: usize) {
        self.count += 1;
        if self.count > L_NODES {
            self.err(path.into(), ko("ui.8da871ddf1c0"));
            return;
        }
        if depth > L_DEPTH {
            self.err(path.into(), ko("ui.d51d4b788d6d"));
            return;
        }
        if let Some(Value::Number(_)) = n {
            return;
        }
        let Some(nv) = n.filter(|v| v.is_object()) else {
            self.err(path.into(), ko("ui.5a571ea7767d"));
            return;
        };
        let lim = |k: &str| format!("{}{}", k, ko("ui.4a2b840bfeef"));
        if nv.get("field").is_some() {
            self.only(nv, &["field", "back"], path);
            if !s_in(nv.get("field"), &FIELDS) {
                self.err_a(format!("{path}.field"), ko("ui.19ef94b70f5b"), &FIELDS);
            }
            if Self::back_bad(nv.get("back")) {
                self.err(format!("{path}.back"), lim("0~1000"));
            }
            return;
        }
        if nv.get("ind").is_some() {
            self.only(nv, &["ind", "period", "of", "back", "mult", "fast", "slow", "signal"], path);
            if !js_in(nv.get("ind"), &INDICATORS) {
                self.err_a(format!("{path}.ind"), ko("ui.4ea34d20ae86"), &INDICATORS);
            }
            let ind = nv.get("ind").and_then(|x| x.as_str());
            if ind == Some("macd") || ind == Some("macdSignal") {
                for k in ["fast", "slow", "signal"] {
                    if nv.get(k).is_some() && !Self::int(nv.get(k), L_PERIOD) {
                        self.err(format!("{path}.{k}"), lim("1~1000"));
                    }
                }
            } else if !Self::int(nv.get("period"), L_PERIOD) {
                self.err(format!("{path}.period"), format!("{}1000{}", ko("ui.4ed04760447d"), ko("ui.4a2b840bfeef")));
            }
            if nv.get("mult").is_some() && !nv["mult"].as_f64().is_some_and(|f| f > 0.0 && f <= 10.0) {
                self.err(format!("{path}.mult"), ko("ui.7f67b89e8ec2"));
            }
            if nv.get("of").is_some() {
                if ind == Some("atr") {
                    self.err(format!("{path}.of"), ko("ui.961d8c733011"));
                } else {
                    self.value(nv.get("of"), &format!("{path}.of"), depth + 1);
                }
            }
            if Self::back_bad(nv.get("back")) {
                self.err(format!("{path}.back"), lim("0~1000"));
            }
            return;
        }
        if nv.get("fn").is_some() {
            self.only(nv, &["fn", "of", "bars", "back"], path);
            if !js_in(nv.get("fn"), &FUNCTIONS) {
                self.err_a(format!("{path}.fn"), ko("ui.a85bb3df1e7e"), &FUNCTIONS);
            }
            if !Self::int(nv.get("bars"), L_BARS) {
                self.err(format!("{path}.bars"), format!("{}1000{}", ko("ui.cf613f907c07"), ko("ui.4a2b840bfeef")));
            }
            if nv.get("of").is_none() {
                self.err(format!("{path}.of"), ko("ui.ad3125c727f0"));
            } else {
                self.value(nv.get("of"), &format!("{path}.of"), depth + 1);
            }
            return;
        }
        if nv.get("math").is_some() {
            self.only(nv, &["math", "left", "right"], path);
            if !s_in(nv.get("math"), &MATH) {
                self.err_a(format!("{path}.math"), ko("ui.02d065cb7fe3"), &MATH);
            }
            self.value(nv.get("left"), &format!("{path}.left"), depth + 1);
            self.value(nv.get("right"), &format!("{path}.right"), depth + 1);
            return;
        }
        self.err(path.into(), ko("ui.8ca017b7c49f"));
    }
    fn bool(&mut self, n: Option<&Value>, path: &str, depth: usize) {
        self.count += 1;
        if self.count > L_NODES {
            self.err(path.into(), ko("ui.8da871ddf1c0"));
            return;
        }
        if depth > L_DEPTH {
            self.err(path.into(), ko("ui.d51d4b788d6d"));
            return;
        }
        let Some(nv) = n.filter(|v| v.is_object() && v.get("op").is_some_and(|o| o.is_string())) else {
            self.err(path.into(), ko("ui.c5f88012dae5"));
            return;
        };
        let op = nv["op"].as_str().unwrap();
        if COMPARE.contains(&op) || CROSS.contains(&op) {
            self.only(nv, &["op", "left", "right"], path);
            self.value(nv.get("left"), &format!("{path}.left"), depth + 1);
            self.value(nv.get("right"), &format!("{path}.right"), depth + 1);
            return;
        }
        if LOGIC.contains(&op) {
            self.only(nv, &["op", "args"], path);
            match nv.get("args").and_then(|a| a.as_array()).filter(|a| (1..=30).contains(&a.len())) {
                None => self.err(format!("{path}.args"), ko("ui.74664999aa8b")),
                Some(a) => {
                    for (i, x) in a.iter().enumerate() {
                        self.bool(Some(x), &format!("{path}.args[{i}]"), depth + 1);
                    }
                }
            }
            return;
        }
        if op == "not" {
            self.only(nv, &["op", "arg"], path);
            self.bool(nv.get("arg"), &format!("{path}.arg"), depth + 1);
            return;
        }
        if EVENTS.contains(&op) {
            self.only(nv, &["op", "arg", "bars"], path);
            if !Self::int(nv.get("bars"), L_BARS) {
                self.err(format!("{path}.bars"), format!("{}1000{}", ko("ui.cf613f907c07"), ko("ui.4a2b840bfeef")));
            }
            self.bool(nv.get("arg"), &format!("{path}.arg"), depth + 1);
            return;
        }
        let mut all: Vec<&str> = Vec::new();
        all.extend(COMPARE);
        all.extend(CROSS);
        all.extend(LOGIC);
        all.push("not");
        all.extend(EVENTS);
        self.err_a(format!("{path}.op"), ko("ui.1f9d5bd9a376"), &all);
    }
}

/// `validate(node, kind)` of renderer/formula.mjs: `[{path, message, allowed?}]` (empty = valid).
pub fn formula_validate(node: Option<&Value>, kind: &str) -> Vec<Value> {
    let mut f = F { errs: vec![], count: 0 };
    if kind == "value" {
        f.value(node, "$", 0);
    } else {
        f.bool(node, "$", 0);
    }
    f.errs
}
