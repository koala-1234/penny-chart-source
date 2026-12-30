//! Port of `shelf-schema.cjs`: toolbar (shelf) defaults, validation and the profile migrations (`migrateChrome`).
//! No channels of its own; `presentation.rs` calls it. Catalog = `shelf-catalog.json` compiled in.
//! Same key order as the JS objects (serde_json `preserve_order`; `{...e, x}` appends x unless e already has it).
//! Differences: a non-object `chrome`/`shelves`/`quickActions` value is treated as absent (the JS spreads strings into
//! index keys or throws on `null`); keys holding `undefined` inside nested objects count as absent.
use serde_json::{json, Map, Value};
use std::sync::OnceLock;

type R<T> = Result<T, String>;

pub const SIDES: [&str; 5] = ["left", "top", "right", "head", "bottom"];
pub const TICKER_IDS: [&str; 27] = [
    "ES", "NQ", "RTY", "YM", "VIX", "DXY", "USDKRW", "USDJPY", "US2Y", "US5Y", "US10Y", "US30Y", "US10Y2Y", "JP5Y", "JP10Y", "JP30Y", "KR5Y", "KR10Y", "KR30Y",
    "GOLD", "SILVER", "COPPER", "OIL", "BRENT", "NATGAS", "BTC", "ETH",
];
pub const SHELF_VERSION: i64 = 22;
pub const PALETTE: [&str; 9] = ["blue", "red", "green", "yellow", "orange", "purple", "cyan", "pink", "white"];
const WEIGHTS: [&str; 2] = ["normal", "bold"];
const SIZES: [&str; 3] = ["s", "m", "l"];
const CELL_SIDES: [&str; 3] = ["head", "bottom", "top"];
const REPEAT_ACTIONS: [&str; 3] = ["textCell", "separator", "folder"];
/// 4.1.0: the functions of the 기능 폴더 a fresh (or older) toolbar gets
const FOLDER_DEFAULT: [&str; 4] = ["screener", "compass", "heatmap", "tradingAgents"];
const FOLDER_MAX: usize = 30;
const NOT_IN_FOLDER: [&str; 5] = ["folder", "separator", "textCell", "textCellNote", "textCellNews"];
const LABELED: [&str; 3] = ["screener", "compass", "heatmap"];
const MAX_BOTTOM_CELLS: usize = 3;
const OLD_LEFT: [&str; 6] = ["draw_cursor", "draw_trend-line", "draw_horizontal-line", "draw_rectangle", "draw_text", "undo"];

struct Catalog {
    actions: Vec<String>,
    icons: Vec<String>,
}
fn catalog() -> &'static Catalog {
    static C: OnceLock<Catalog> = OnceLock::new();
    C.get_or_init(|| {
        let v: Value = serde_json::from_str(include_str!("../../../shelf-catalog.json")).unwrap_or(Value::Null);
        let list = |k: &str| v[k].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
        Catalog { actions: list("actions"), icons: list("icons") }
    })
}
fn is_action(v: &Value) -> bool {
    v.as_str().is_some_and(|s| catalog().actions.iter().any(|a| a == s))
}
fn is_icon(v: &Value) -> bool {
    v.as_str().is_some_and(|s| catalog().icons.iter().any(|a| a == s))
}
/// A saved toolbar may name an action or icon this version does not have: drop the action, reset the icon.
pub fn drop_unknown(value: &Value) -> Value {
    let mut v = value.clone();
    for list in v.as_object_mut().into_iter().flat_map(|o| o.values_mut()).filter_map(|l| l.as_array_mut()) {
        list.retain(|e| e.get("action").map_or(true, |a| !a.is_string() || is_action(a)));
        for e in list.iter_mut() {
            if e.get("icon").is_some_and(|i| i.is_string() && !is_icon(i)) {
                e["icon"] = json!("auto");
            }
            if let Some(items) = e.get_mut("folder").and_then(|f| f.get_mut("items")).and_then(|i| i.as_array_mut()) {
                items.retain(|a| !a.is_string() || is_action(a));
            }
        }
    }
    v
}
fn in_list(v: &Value, list: &[&str]) -> bool {
    v.as_str().is_some_and(|s| list.contains(&s))
}

fn defaults(side: &str) -> &'static [&'static str] {
    match side {
        "top" => &[
            "screener", "compass", "heatmap", "tradingAgents", "separator", "interval_1m", "interval_3m", "interval_5m", "interval_15m",
            "interval_30m", "interval_1h", "interval_4h", "interval_1d", "interval_1W", "interval_1mo", "intervalCustom", "separator", "candlesMenu", "sessions",
            "indicators", "layoutMenu", "fitView", "screenshot", "screenshotCopy", "watermark", "leverageLink", "mobileSync", "chartDisplay",
        ],
        "left" => &[
            "draw_cursor", "draw_brush", "draw_highlighter", "magnet", "draw_trend-line", "draw_parallel-channel", "draw_fib-retracement", "draw_rectangle",
            "draw_cyclic-lines", "draw_xabcd-pattern", "draw_dedekind-tessellation", "draw_arrow-up", "draw_long-position", "draw_anchored-vwap", "draw_price-range",
            "draw_text", "keepTool", "drawingsLock", "drawingsVisible", "deleteSelected", "insertImage", "layerGroup", "layerMerge", "layerSplit", "undo", "redo",
        ],
        "right" => &["watchPanel", "orderPanel", "aiPanel", "newsPanel", "accountPanel"],
        "head" => &["textCell"],
        _ => &["textCellNews"],
    }
}

/// `keyStyle(action)`
pub fn key_style(action: &str) -> Option<Value> {
    Some(match action {
        "draw_trend-line" => json!({"color": "blue", "weight": "bold"}),
        "draw_horizontal-line" => json!({"color": "yellow", "weight": "bold"}),
        "draw_fib-retracement" => json!({"color": "orange", "weight": "bold"}),
        "draw_parallel-channel" => json!({"color": "cyan", "weight": "bold"}),
        "draw_rectangle" => json!({"color": "green", "weight": "bold"}),
        "draw_text" => json!({"color": "orange", "weight": "bold"}),
        "indicators" => json!({"color": "purple", "weight": "bold"}),
        "screenshot" | "screenshotCopy" => json!({"color": "cyan", "weight": "bold"}),
        "deleteSelected" => json!({"color": "red"}),
        _ => return None,
    })
}

pub fn default_shelves() -> Map<String, Value> {
    let mut s = base_shelves();
    add_folder(&mut s);
    s
}
/// `addFolder(shelves)`
fn add_folder(s: &mut Shelves) {
    let uid = free_uid(&uids(s), "v22-folder");
    let top = side_mut(s, "top");
    let inside = |e: &Value| FOLDER_DEFAULT.contains(&act(e));
    let at = top.iter().position(inside).unwrap_or(0);
    if top.iter().filter(|e| !inside(e)).count() >= 64 {
        return;
    }
    top.retain(|e| !inside(e));
    top.insert(at, json!({"uid": uid, "action": "folder", "icon": "auto", "label": true, "folder": {"name": "", "items": FOLDER_DEFAULT}}));
}
/// `validateFolder(folder, action)`
fn validate_folder(folder: Option<&Value>, action: &str) -> R<Option<Value>> {
    if action != "folder" {
        return if folder.is_some() { Err("폴더가 아닌 아이콘에는 폴더 설정을 쓸 수 없습니다.".into()) } else { Ok(None) };
    }
    let Some(f) = folder else { return Ok(Some(json!({"name": "", "items": []}))) };
    let Some(o) = f.as_object().filter(|o| o.keys().all(|k| k == "name" || k == "items")) else { return Err("폴더 설정을 확인하세요.".into()) };
    let name = match o.get("name") {
        None => "",
        Some(v) => v.as_str().filter(|s| s.encode_utf16().count() <= 20 && !s.chars().any(|c| c <= '\u{1f}')).ok_or("폴더 이름은 20자 이내여야 합니다.")?,
    };
    let bad = "폴더에 넣은 기능을 확인하세요.";
    let items: Vec<Value> = match o.get("items") {
        None => vec![],
        Some(v) => v.as_array().filter(|a| a.len() <= FOLDER_MAX).ok_or(bad)?.clone(),
    };
    if items.iter().enumerate().any(|(i, x)| items[..i].contains(x) || !is_action(x) || in_list(x, &NOT_IN_FOLDER)) {
        return Err(bad.into());
    }
    Ok(Some(json!({"name": name, "items": items})))
}
fn base_shelves() -> Map<String, Value> {
    let mut out = Map::new();
    for side in SIDES {
        let list: Vec<Value> = defaults(side)
            .iter()
            .filter(|a| catalog().actions.iter().any(|x| x == *a))
            .enumerate()
            .map(|(i, action)| {
                let mut e = Map::new();
                e.insert("uid".into(), json!(format!("{side}-{i}")));
                e.insert("action".into(), json!(action));
                e.insert("icon".into(), json!("auto"));
                if LABELED.contains(action) {
                    e.insert("label".into(), json!(true));
                }
                if let Some(s) = key_style(action) {
                    e.insert("style".into(), s);
                }
                if *action == "textCell" {
                    e.insert("cell".into(), json!({"kind": "info", "items": [], "width": 0}));
                }
                if *action == "textCellNews" {
                    e.insert("action".into(), json!("textCell"));
                    e.insert("cell".into(), json!({"kind": "news", "scope": "mixed", "width": 0}));
                }
                Value::Object(e)
            })
            .collect();
        out.insert(side.into(), Value::Array(list));
    }
    out
}

/// `validateStyle(s)`; `s` None = undefined.
pub fn validate_style(s: Option<&Value>) -> R<Option<Value>> {
    let Some(s) = s else { return Ok(None) };
    let Some(o) = s.as_object() else { return Err("아이콘 모양 설정을 확인하세요.".into()) };
    if o.keys().any(|k| !["color", "weight", "size", "emph"].contains(&k.as_str())) {
        return Err("아이콘 모양 설정을 확인하세요.".into());
    }
    let mut out = Map::new();
    if let Some(c) = o.get("color") {
        if !in_list(c, &PALETTE) {
            return Err("아이콘 색상을 확인하세요.".into());
        }
        out.insert("color".into(), c.clone());
    }
    if let Some(w) = o.get("weight") {
        if !in_list(w, &WEIGHTS) {
            return Err("아이콘 굵기를 확인하세요.".into());
        }
        if w != "normal" {
            out.insert("weight".into(), w.clone());
        }
    }
    if let Some(z) = o.get("size") {
        if !in_list(z, &SIZES) {
            return Err("아이콘 크기를 확인하세요.".into());
        }
        if z != "m" {
            out.insert("size".into(), z.clone());
        }
    }
    if let Some(e) = o.get("emph") {
        let Some(b) = e.as_bool() else { return Err("아이콘 강조 설정을 확인하세요.".into()) };
        if b {
            out.insert("emph".into(), json!(true));
        }
    }
    Ok((!out.is_empty()).then_some(Value::Object(out)))
}

fn int_value(v: &Value) -> Value {
    super::ui_common::num(v.as_f64().unwrap_or(0.0))
}

/// `validateCell(cell, action)`; `cell` None = undefined.
pub fn validate_cell(cell: Option<&Value>, action: &Value) -> R<Option<Value>> {
    if action != "textCell" {
        if cell.is_some() {
            return Err("글씨칸이 아닌 아이콘에는 글씨칸 설정을 쓸 수 없습니다.".into());
        }
        return Ok(None);
    }
    let Some(cell) = cell else { return Ok(Some(json!({"kind": "info", "items": [], "width": 0}))) };
    let Some(o) = cell.as_object() else { return Err("글씨칸 설정을 확인하세요.".into()) };
    if o.keys().any(|k| !["kind", "items", "text", "width", "scope"].contains(&k.as_str())) {
        return Err("글씨칸 설정을 확인하세요.".into());
    }
    let kind = o.get("kind").cloned().unwrap_or(Value::Null);
    if !in_list(&kind, &["info", "text", "news"]) {
        return Err("글씨칸 종류를 확인하세요.".into());
    }
    let width = o.get("width").cloned().unwrap_or(json!(0));
    let wf = width.as_f64().unwrap_or(f64::NAN);
    if !super::ui_common::is_integer(&width) || wf < 0.0 || wf > 900.0 || (wf > 0.0 && wf < 40.0) {
        return Err("글씨칸 너비는 0(자동) 또는 40~900 입니다.".into());
    }
    let width = int_value(&width);
    if kind == "news" {
        let scope = o.get("scope").cloned().unwrap_or(json!("mixed"));
        if !in_list(&scope, &["mixed", "urgent", "global", "korea"]) {
            return Err("뉴스 범위를 확인하세요.".into());
        }
        return Ok(Some(json!({"kind": "news", "scope": scope, "width": width})));
    }
    if kind == "info" {
        let items = o.get("items").cloned().unwrap_or(json!([]));
        let bad = match items.as_array() {
            Some(a) => {
                let mut uniq: Vec<&Value> = Vec::new();
                for x in a {
                    if !uniq.contains(&x) {
                        uniq.push(x);
                    }
                }
                a.len() > TICKER_IDS.len() || uniq.len() != a.len() || a.iter().any(|id| !in_list(id, &TICKER_IDS))
            }
            None => true,
        };
        if bad {
            return Err("글씨칸 시세 항목을 확인하세요.".into());
        }
        return Ok(Some(json!({"kind": "info", "items": items, "width": width})));
    }
    let text = o.get("text").cloned().unwrap_or(json!(""));
    let ok = text.as_str().is_some_and(|t| crate::jsutil::len16(t) <= 120 && !t.chars().any(|c| (c as u32) < 0x20));
    if !ok {
        return Err("글씨칸 글은 120자 이내여야 합니다.".into());
    }
    Ok(Some(json!({"kind": "text", "text": text, "width": width})))
}

fn valid_uid(v: &Value) -> bool {
    v.as_str().is_some_and(|s| (1..=80).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
}

/// `validateShelves(value)`
pub fn validate_shelves(value: &Value) -> R<Map<String, Value>> {
    // an array is an object to JS: its index keys fail the side check, an empty one fails at the first side
    if let Value::Array(a) = value {
        return Err(if a.is_empty() { "한 도구바에는 최대 64개를 넣을 수 있습니다." } else { "도구바 위치를 확인하세요." }.into());
    }
    let Some(o) = value.as_object() else { return Err("도구바 위치를 확인하세요.".into()) };
    if o.keys().any(|k| !SIDES.contains(&k.as_str())) {
        return Err("도구바 위치를 확인하세요.".into());
    }
    let mut seen: Vec<String> = Vec::new();
    let mut out = Map::new();
    for side in SIDES {
        let Some(entries) = o.get(side).and_then(|v| v.as_array()).filter(|a| a.len() <= 64) else {
            return Err("한 도구바에는 최대 64개를 넣을 수 있습니다.".into());
        };
        if side == "bottom" && entries.iter().filter(|e| e.get("action").is_some_and(|a| a == "textCell")).count() > MAX_BOTTOM_CELLS {
            return Err(format!("바텀에는 글씨칸을 최대 {MAX_BOTTOM_CELLS}개까지 넣을 수 있습니다."));
        }
        let mut here: Vec<String> = Vec::new();
        let mut list = Vec::new();
        for e in entries {
            let uid = e.get("uid").cloned().unwrap_or(Value::Null);
            let action = e.get("action").cloned().unwrap_or(Value::Null);
            let icon = e.get("icon").cloned().unwrap_or(Value::Null);
            if super::ui_common::falsy(e) || !valid_uid(&uid) || seen.iter().any(|s| uid == **s) || !is_action(&action) || !is_icon(&icon) {
                return Err("아이콘 설정을 확인하세요.".into());
            }
            let a = action.as_str().unwrap_or("").to_string();
            if a == "textCell" && !CELL_SIDES.contains(&side) {
                return Err("글씨칸은 헤드(맨 위 줄)·바텀(맨 아래 줄)·상단 도구바에서만 쓸 수 있습니다.".into());
            }
            if here.contains(&a) && !REPEAT_ACTIONS.contains(&a.as_str()) {
                return Err("같은 도구바에는 같은 기능을 한 번만 넣을 수 있습니다.".into());
            }
            here.push(a.clone());
            seen.push(uid.as_str().unwrap_or("").to_string());
            let label = e.get("label");
            if label.is_some_and(|l| !l.is_boolean()) {
                return Err("아이콘 글씨 표시 설정을 확인하세요.".into());
            }
            let style = validate_style(e.get("style"))?;
            let cell = validate_cell(e.get("cell"), &action)?;
            let folder = validate_folder(e.get("folder"), &a)?;
            let mut m = Map::new();
            m.insert("uid".into(), uid);
            m.insert("action".into(), action);
            m.insert("icon".into(), icon);
            if label == Some(&json!(true)) && a != "textCell" && a != "separator" {
                m.insert("label".into(), json!(true));
            }
            if let Some(s) = style {
                m.insert("style".into(), s);
            }
            if let Some(c) = cell {
                m.insert("cell".into(), c);
            }
            if let Some(f) = folder {
                m.insert("folder".into(), f);
            }
            list.push(Value::Object(m));
        }
        out.insert(side.into(), Value::Array(list));
    }
    Ok(out)
}

fn validate_flags(value: Option<&Value>, dflt: bool, msg: &str) -> R<Value> {
    let Some(v) = value else { return Ok(json!({"top": dflt, "left": dflt, "right": dflt})) };
    let Some(o) = v.as_object() else { return Err(msg.into()) };
    if o.iter().any(|(k, x)| !SIDES.contains(&k.as_str()) || !x.is_boolean()) {
        return Err(msg.into());
    }
    let mut out = Map::new();
    for side in SIDES {
        let b = o.get(side).and_then(|x| x.as_bool());
        out.insert(side.into(), json!(if dflt { b != Some(false) } else { b == Some(true) }));
    }
    Ok(Value::Object(out))
}
/// `validateVisible(value)`
pub fn validate_visible(value: Option<&Value>) -> R<Value> {
    validate_flags(value, true, "도구바 표시 설정을 확인하세요.")
}
/// `validateLabels(value)`
pub fn validate_labels(value: Option<&Value>) -> R<Value> {
    validate_flags(value, false, "도구바 글씨 표시 설정을 확인하세요.")
}

/// `dedupeShelves(value)`
pub fn dedupe_shelves(value: &Value) -> Value {
    let Some(o) = value.as_object() else { return value.clone() };
    let mut out = Map::new();
    for (side, list) in o {
        let Some(a) = list.as_array() else {
            out.insert(side.clone(), list.clone());
            continue;
        };
        let mut seen: Vec<Value> = Vec::new();
        let kept: Vec<Value> = a
            .iter()
            .filter(|e| {
                let action = e.get("action").cloned().unwrap_or(Value::Null);
                let not_obj = super::ui_common::falsy(e) || !(e.is_object() || e.is_array());
                if !not_obj && action == "textCell" && (!CELL_SIDES.contains(&side.as_str()) || e.get("cell").and_then(|c| c.get("kind")).is_some_and(|k| k == "hint")) {
                    return false;
                }
                if not_obj || (seen.contains(&action) && !in_list(&action, &REPEAT_ACTIONS)) {
                    return not_obj;
                }
                seen.push(action);
                true
            })
            .cloned()
            .collect();
        out.insert(side.clone(), Value::Array(kept));
    }
    Value::Object(out)
}

/// `(x || 1)` / `(x || 0)` then numeric `<` as JS does for the version fields.
pub fn version_of(v: Option<&Value>, dflt: f64) -> f64 {
    match v {
        Some(x) if !super::ui_common::falsy(x) => super::ui_common::to_number(x),
        _ => dflt,
    }
}

type Shelves = Map<String, Value>;
fn side_mut<'a>(s: &'a mut Shelves, side: &str) -> &'a mut Vec<Value> {
    if !matches!(s.get(side), Some(Value::Array(_))) {
        s.insert(side.into(), json!([]));
    }
    s.get_mut(side).and_then(|v| v.as_array_mut()).unwrap()
}
fn act(e: &Value) -> &str {
    e.get("action").and_then(|a| a.as_str()).unwrap_or("")
}
fn anywhere(s: &Shelves, action: &str) -> bool {
    s.values().any(|l| l.as_array().is_some_and(|a| a.iter().any(|e| act(e) == action)))
}
fn uids(s: &Shelves) -> Vec<String> {
    s.values().flat_map(|l| l.as_array().cloned().unwrap_or_default()).map(|e| e.get("uid").map(crate::jsutil::js_string).unwrap_or_else(|| "undefined".into())).collect()
}
fn free_uid(used: &[String], base: &str) -> String {
    let mut uid = base.to_string();
    let mut n = 1;
    while used.contains(&uid) {
        uid = format!("{base}-{n}");
        n += 1;
    }
    uid
}
fn find(list: &[Value], action: &str) -> Option<usize> {
    list.iter().position(|e| act(e) == action)
}
fn entry(uid: &str, action: &str) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("uid".into(), json!(uid));
    m.insert("action".into(), json!(action));
    m.insert("icon".into(), json!("auto"));
    m
}
/// `{...e, k: v}`
fn with(e: &Value, k: &str, v: Value) -> Value {
    let mut m = e.as_object().cloned().unwrap_or_default();
    m.insert(k.into(), v);
    Value::Object(m)
}

/// `migrateChrome(saved)`; `saved` None = undefined (non-objects are treated as `{}`).
pub fn migrate_chrome(saved: Option<&Value>) -> Value {
    let empty = Map::new();
    let saved = saved.and_then(|v| v.as_object()).unwrap_or(&empty);
    let get = |k: &str| saved.get(k);
    let ver = version_of(get("shelfVersion"), 1.0);
    let mut shelves: Option<Shelves> = None;
    if let Some(sv) = get("shelves").filter(|v| !super::ui_common::falsy(v)) {
        if let Some(so) = sv.as_object() {
            let d = default_shelves();
            let mut merged = Map::new();
            merged.insert("head".into(), d["head"].clone());
            merged.insert("bottom".into(), d["bottom"].clone());
            for (k, v) in so {
                merged.insert(k.clone(), v.clone());
            }
            shelves = validate_shelves(&dedupe_shelves(&drop_unknown(&Value::Object(merged)))).ok();
        }
    }
    let mut sh: Shelves;
    let fresh = shelves.is_none();
    match shelves {
        None => {
            sh = base_shelves();
            let qa: Vec<Value> = match get("quickActions") {
                Some(Value::Array(a)) => a.clone(),
                Some(Value::String(s)) => s.chars().map(|c| json!(c.to_string())).collect(),
                _ => vec![],
            };
            for action in qa {
                let top = side_mut(&mut sh, "top");
                if is_action(&action) && !top.iter().any(|e| e.get("action") == Some(&action)) {
                    let n = top.len();
                    top.push(json!({"uid": format!("legacy-{n}"), "action": action, "icon": "auto"}));
                }
            }
            if get("rightOff").is_some_and(|v| !super::ui_common::falsy(v)) {
                sh.insert("right".into(), json!([]));
            }
        }
        Some(s) => {
            sh = s;
            if ver < 9.0 {
                let left_ids: Vec<&str> = sh["left"].as_array().map(|a| a.iter().map(act).collect()).unwrap_or_default();
                if left_ids.join(",") == OLD_LEFT.join(",") {
                    let l: Vec<Value> = default_shelves()["left"].as_array().unwrap().iter().enumerate().map(|(i, e)| with(e, "uid", json!(format!("l2-{i}")))).collect();
                    sh.insert("left".into(), Value::Array(l));
                }
                for side in SIDES {
                    let l = side_mut(&mut sh, side);
                    for e in l.iter_mut() {
                        if e.get("style").is_some_and(|s| !super::ui_common::falsy(s)) {
                            continue;
                        }
                        if let Some(st) = key_style(act(e)) {
                            *e = with(e, "style", st);
                        }
                    }
                }
                let bottom = side_mut(&mut sh, "bottom");
                let kinds: Vec<String> = bottom
                    .iter()
                    .filter(|e| act(e) == "textCell")
                    .map(|e| e.get("cell").and_then(|c| c.get("kind")).map(|k| if k.is_null() { String::new() } else { crate::jsutil::js_string(k) }).unwrap_or_default())
                    .collect();
                let kinds = kinds.join(",");
                if bottom.len() == kinds.split(',').count() && (kinds == "info" || kinds == "info,hint") {
                    *bottom = vec![json!({"uid": "bottom-news", "action": "textCell", "icon": "auto", "cell": {"kind": "news", "scope": "mixed", "width": 0}})];
                }
            }
        }
    }
    for side in ["top", "left", "right"] {
        if sh.contains_key(side) {
            side_mut(&mut sh, side).retain(|e| act(e) != "linkMenu");
        }
    }
    if ver < 10.0 {
        let mut all = uids(&sh);
        let mut after = "draw_cursor".to_string();
        for action in ["draw_brush", "draw_highlighter", "magnet"] {
            let left = side_mut(&mut sh, "left");
            if left.iter().any(|e| act(e) == action) {
                after = action.into();
                continue;
            }
            if left.len() >= 64 {
                continue;
            }
            let uid = free_uid(&all, &format!("v10-{}", action.replace('_', "-")));
            all.push(uid.clone());
            let i = find(left, &after);
            left.insert(i.map_or(0, |i| i + 1), Value::Object(entry(&uid, action)));
            after = action.into();
        }
    }
    if ver < 11.0 {
        let missing: Vec<&str> = ["screener", "compass"].into_iter().filter(|a| !anywhere(&sh, a)).collect();
        let top = side_mut(&mut sh, "top");
        if !missing.is_empty() && top.len() + missing.len() < 64 {
            let mut add: Vec<Value> = missing
                .iter()
                .map(|a| {
                    let mut e = entry(&format!("v11-{a}"), a);
                    if LABELED.contains(a) {
                        e.insert("label".into(), json!(true));
                    }
                    Value::Object(e)
                })
                .collect();
            if !top.is_empty() && act(&top[0]) != "separator" {
                add.push(Value::Object(entry("v11-sep", "separator")));
            }
            top.splice(0..0, add);
        }
    }
    if ver < 9.0 && !anywhere(&sh, "mobileSync") {
        let top = side_mut(&mut sh, "top");
        let at = find(top, "watermark").map_or(top.len(), |i| i + 1);
        top.insert(at, Value::Object(entry("v9-mobileSync", "mobileSync")));
    }
    if ver < 7.0 {
        let put = |sh: &mut Shelves, side: &str, after: &str, list: &[&str]| {
            let mut after = after.to_string();
            for action in list {
                if anywhere(sh, action) {
                    continue;
                }
                let l = side_mut(sh, side);
                let at = find(l, &after).map_or(l.len(), |i| i + 1);
                l.insert(at, Value::Object(entry(&format!("v7-{action}"), action)));
                after = action.to_string();
            }
        };
        put(&mut sh, "top", "screenshotCopy", &["watermark"]);
        put(&mut sh, "left", "deleteSelected", &["insertImage", "layerGroup", "layerMerge", "layerSplit"]);
    }
    if ver < 6.0 && !side_mut(&mut sh, "top").iter().any(|e| act(e) == "sessions") {
        let top = side_mut(&mut sh, "top");
        let at = find(top, "candlesMenu").map_or(top.len().min(2), |i| i + 1);
        top.insert(at, json!({"uid": "sessions-top", "action": "sessions", "icon": "auto", "style": {"color": "yellow", "weight": "bold"}}));
    }
    if ver < 5.0 {
        for side in ["top", "left", "right"] {
            let l = side_mut(&mut sh, side);
            if let Some(i) = find(l, "screenshot") {
                if !l.iter().any(|e| act(e) == "screenshotCopy") {
                    l.insert(i + 1, json!({"uid": format!("copy-{side}"), "action": "screenshotCopy", "icon": "auto", "style": {"color": "cyan", "weight": "bold"}}));
                }
            }
        }
    }
    // the once-only launchers: (version, action, uid base, after, fallback at end?, label)
    let once = |sh: &mut Shelves, v: f64, action: &str, after: &str, at_end: bool, label: bool| {
        if ver < v && !anywhere(sh, action) && side_mut(sh, "top").len() < 64 {
            let used = uids(sh);
            let uid = free_uid(&used, &format!("v{}-{action}", v as i64));
            let top = side_mut(sh, "top");
            let at = match find(top, after) {
                Some(i) => i + 1,
                None if at_end => top.len(),
                None => 0,
            };
            let mut e = entry(&uid, action);
            if label {
                e.insert("label".into(), json!(true));
            }
            top.insert(at, Value::Object(e));
        }
    };
    once(&mut sh, 19.0, "aiRange", "chartDisplay", true, false);
    once(&mut sh, 17.0, "heatmap", "compass", false, true);
    if ver < 16.0 && !anywhere(&sh, "chartDisplay") {
        let top = side_mut(&mut sh, "top");
        let at = find(top, "mobileSync").map_or(top.len(), |i| i + 1);
        top.insert(at, Value::Object(entry("v16-chartDisplay", "chartDisplay")));
    }
    once(&mut sh, 15.0, "leverageLink", "watermark", true, false);
    let shelf_visible = validate_visible(get("shelfVisible")).unwrap_or_else(|_| validate_visible(None).unwrap());
    let mut shelf_labels = validate_labels(get("shelfLabels")).unwrap_or_else(|_| validate_labels(None).unwrap());
    if ver < 20.0 {
        let keys: Vec<String> = sh.keys().cloned().collect();
        for side in keys {
            side_mut(&mut sh, &side).retain(|e| act(e) != "aiRange");
        }
    }
    once(&mut sh, 21.0, "tradingAgents", "heatmap", true, false);
    if fresh || ver < 22.0 {
        add_folder(&mut sh);
    }
    let on = |k: &str| shelf_labels.get(k) == Some(&json!(true));
    if on("top") || on("left") || on("right") {
        let flags: Vec<(&str, bool)> = ["top", "left", "right"].iter().map(|s| (*s, on(s))).collect();
        for (side, f) in flags {
            if !f {
                continue;
            }
            for e in side_mut(&mut sh, side).iter_mut() {
                let a = act(e);
                let keep = a == "textCell" || a == "separator" || a.starts_with("range_") || (a.starts_with("interval_") && !a.starts_with("interval_1mo"));
                if !keep {
                    *e = with(e, "label", json!(true));
                }
            }
        }
        shelf_labels = validate_labels(None).unwrap();
    }
    let mut out = Map::new();
    out.insert("leftTop".into(), json!(false));
    out.insert("leftHidden".into(), json!([]));
    out.insert("rightHidden".into(), json!([]));
    out.insert("rightOff".into(), json!(false));
    for (k, v) in saved {
        out.insert(k.clone(), v.clone());
    }
    out.insert("leftClassic".into(), json!(get("leftClassic") != Some(&json!(false))));
    out.insert("shelfVersion".into(), json!(SHELF_VERSION));
    out.insert("shelves".into(), Value::Object(sh));
    out.insert("shelfVisible".into(), shelf_visible);
    out.insert("shelfLabels".into(), shelf_labels);
    Value::Object(out)
}
