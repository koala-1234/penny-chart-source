//! Port of `watch-sync.cjs` (copy of the Android app's `watch-sync.mjs`): per-item watchlist sync between one PC and
//! one phone (the phone is the authority; the PC sends numbered changes, the phone answers with its whole list + ack).
//! No IPC channels and no files: lan-sync and relay-client call these. The PC side (`new_pc_sync`, `pc_local_changed`,
//! `pc_outbox`, `pc_apply_authority`) delegates to `relay_common` (ported by the relay agent). All state objects
//! are plain JSON (`serde_json::Value`) mutated in place like the JS, so the saved state bytes stay the same.
//!
//! Pub API = the JS exports: `syncable`, `clean_item`, `same_item`, `watch_key`, `new_phone_sync`, `phone_sync`, `tick`,
//! `record_local`, `apply_ops`, `adopt_pc`, `authority`, `new_pc_sync`, `pc_local_changed`, `pc_outbox`,
//! `pc_apply_authority`. `now` arguments are the JS `Date.now()` default when `None`.
//!
//! Known differences: inputs that make the JS throw a V8 TypeError (a `null` entry inside a watch list given to
//! `apply_ops`, a non-iterable `ops` in `adopt_pc`) are skipped instead of throwing. A missing `provider` in a
//! cleaned item is left out of the object (the JS keeps an `undefined` property, which JSON.stringify drops too).
use super::main_locale::t;
use super::sec_common::{js_number, now_ms, num};
use crate::jsutil::{js_string, slice16};
use serde_json::{json, Map, Value};

pub const SYNC_PROVIDERS: [&str; 3] = ["pc", "upbit", "binance"];
const TOMB_MAX: usize = 500;
const TOMB_MS: f64 = 180.0 * 864e5;

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}
/// `String(v)` with None = undefined
fn str_of(v: Option<&Value>) -> String {
    v.map(js_string).unwrap_or_else(|| "undefined".into())
}
/// `a.k` on any JSON value (primitives have no own fields here)
fn get<'a>(v: &'a Value, k: &str) -> Option<&'a Value> {
    v.as_object().and_then(|m| m.get(k))
}
/// `===` for two optional values (undefined == undefined)
fn strict(a: Option<&Value>, b: Option<&Value>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(Value::Number(x)), Some(Value::Number(y))) => x.as_f64() == y.as_f64(),
        (Some(x @ (Value::Null | Value::Bool(_) | Value::String(_))), Some(y)) => x == y,
        _ => false, // objects/arrays: different identities after JSON transport
    }
}

fn sym_ok(s: &str) -> bool {
    (1..=20).contains(&s.len()) && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'.' || c == b'-')
}

/// `watchKey(i)`: `i.provider+':'+i.symbol`
pub fn watch_key(i: &Value) -> String {
    super::relay_common::watch_key(i)
}

pub fn syncable(i: &Value) -> bool {
    super::relay_common::syncable(Some(i))
}

pub fn clean_item(i: &Value) -> Value {
    super::relay_common::clean_item(i)
}

fn name_of(a: &Value) -> String {
    str_of(if truthy(get(a, "name")) { get(a, "name") } else { get(a, "symbol") })
}

/// `sameItem(a,b)`; `None`/null = no item
pub fn same_item(a: Option<&Value>, b: Option<&Value>) -> bool {
    super::relay_common::same_item(a, b)
}

fn map_of(list: Option<&Value>) -> Map<String, Value> {
    super::relay_common::map_of(list)
}

fn obj<'a>(s: &'a mut Value, k: &str) -> &'a mut Map<String, Value> {
    if !s.get(k).is_some_and(Value::is_object) {
        s[k] = json!({});
    }
    s[k].as_object_mut().unwrap()
}

// ---------- phone ----------

pub fn new_phone_sync() -> Value {
    json!({"v": 2, "clock": 0, "stamps": {}, "tomb": {}, "seen": {}, "pc": ""})
}

/// `phoneSync(s)`: the stored state (fixed up in place) or a new one.
pub fn phone_sync(s: Value) -> Value {
    let mut o = if s.is_object() && get(&s, "v").and_then(Value::as_f64) == Some(2.0) { s } else { new_phone_sync() };
    for k in ["stamps", "tomb", "seen"] {
        let keep = matches!(o.get(k), Some(Value::Object(_)) | Some(Value::Array(_)));
        if !keep {
            o[k] = json!({});
        }
    }
    let c = js_number(o.get("clock").unwrap_or(&Value::Null));
    o["clock"] = num(if c.is_nan() || c == 0.0 { 0.0 } else { c });
    let pc = if truthy(o.get("pc")) { js_string(&o["pc"]) } else { String::new() };
    o["pc"] = json!(pc);
    o
}

fn n0(v: Option<&Value>) -> f64 {
    let n = v.map(js_number).unwrap_or(f64::NAN);
    if n.is_nan() {
        0.0
    } else {
        n
    }
}

/// Phone clock: never goes backwards.
pub fn tick(s: &mut Value, now: Option<f64>) -> f64 {
    let now = now.unwrap_or_else(now_ms);
    let n = if now.is_nan() { 0.0 } else { now };
    let c = n.max(n0(s.get("clock")) + 1.0);
    s["clock"] = num(c);
    c
}

fn prune(s: &mut Value, now: f64) {
    let clock = js_number(s.get("clock").unwrap_or(&Value::Null));
    let mut t: Vec<(String, Value, f64)> = obj(s, "tomb")
        .iter()
        .map(|(k, v)| (k.clone(), v.clone(), js_number(v)))
        .filter(|(_, _, at)| *at >= clock - TOMB_MS && *at >= now - TOMB_MS)
        .collect();
    t.sort_by(|a, b| b.2.partial_cmp(&a.2).unwrap_or(std::cmp::Ordering::Equal));
    t.truncate(TOMB_MAX);
    s["tomb"] = Value::Object(t.into_iter().map(|(k, v, _)| (k, v)).collect());
}

/// A local edit on the phone (add / rename / delete). Returns the number of changed items.
pub fn record_local(s: &mut Value, before: &Value, after: &Value, now: Option<f64>) -> u64 {
    let now = now.unwrap_or_else(now_ms);
    let (b, a) = (map_of(Some(before)), map_of(Some(after)));
    let mut n = 0;
    for (k, item) in &a {
        if !same_item(b.get(k), Some(item)) {
            let c = tick(s, Some(now));
            obj(s, "stamps").insert(k.clone(), num(c));
            obj(s, "tomb").shift_remove(k);
            n += 1;
        }
    }
    for k in b.keys() {
        if !a.contains_key(k) {
            let c = tick(s, Some(now));
            obj(s, "tomb").insert(k.clone(), num(c));
            obj(s, "stamps").shift_remove(k);
            n += 1;
        }
    }
    prune(s, now);
    n
}

fn pc_id_ok(s: &str) -> bool {
    (8..=64).contains(&s.len()) && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
}

fn safe_int(v: Option<&Value>) -> Option<f64> {
    let f = v?.as_f64()?;
    (f.fract() == 0.0 && f.abs() <= 9007199254740991.0).then_some(f)
}

/// Changes from the PC, in receipt order. Returns `{watch, changed, ack}`; `watch` is not modified.
pub fn apply_ops(s: &mut Value, watch: &Value, msg: &Value, now: Option<f64>) -> Result<Value, String> {
    let now = now.unwrap_or_else(now_ms);
    let pc = get(msg, "pc").and_then(Value::as_str).filter(|p| pc_id_ok(p));
    let ops_ok = get(msg, "ops").and_then(Value::as_array).is_some_and(|a| a.len() <= 1000);
    if !truthy(Some(msg)) || get(msg, "v").and_then(Value::as_f64) != Some(2.0) || pc.is_none() || !ops_ok {
        return Err(t("en103.main.watchSync.format", &[]));
    }
    let pc = pc.unwrap().to_string();
    let seen = n0(obj(s, "seen").get(&pc));
    let mut ack = seen;
    let mut changed = 0u64;
    let mut list: Vec<Value> = watch.as_array().cloned().unwrap_or_default();
    let mut ops: Vec<&Value> = msg["ops"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|o| truthy(Some(o)) && safe_int(get(o, "seq")).is_some_and(|q| q > seen) && get(o, "k").is_some_and(Value::is_string))
        .collect();
    ops.sort_by(|x, y| safe_int(get(x, "seq")).unwrap().partial_cmp(&safe_int(get(y, "seq")).unwrap()).unwrap());
    for o in ops {
        let seq = safe_int(get(o, "seq")).unwrap();
        ack = ack.max(seq);
        let k = get(o, "k").and_then(Value::as_str).unwrap().to_string();
        let idx = list.iter().position(|w| watch_key(w) == k);
        if truthy(get(o, "item")) {
            let item = clean_item(&o["item"]);
            if !syncable(&item) || watch_key(&item) != k {
                continue;
            }
            match idx {
                None => {
                    if list.len() >= 500 {
                        continue;
                    }
                    list.push(item);
                }
                Some(i) if !same_item(Some(&list[i]), Some(&item)) => {
                    let mut m = list[i].as_object().cloned().unwrap_or_default();
                    m.insert("name".into(), item["name"].clone());
                    list[i] = Value::Object(m);
                }
                Some(_) => continue,
            }
            let c = tick(s, Some(now));
            obj(s, "stamps").insert(k.clone(), num(c));
            obj(s, "tomb").shift_remove(&k);
            changed += 1;
        } else if let Some(i) = idx.filter(|i| syncable(&list[*i])) {
            list.remove(i);
            let c = tick(s, Some(now));
            obj(s, "tomb").insert(k.clone(), num(c));
            obj(s, "stamps").shift_remove(&k);
            changed += 1;
        }
    }
    obj(s, "seen").insert(pc.clone(), num(ack));
    s["pc"] = json!(pc);
    prune(s, now);
    Ok(json!({"watch": list, "changed": changed, "ack": num(ack)}))
}

/// First pairing: the phone takes the PC's list as is; every queued PC change counts as seen.
pub fn adopt_pc(s: &mut Value, msg: &Value) {
    let Some(pc) = get(msg, "pc").and_then(Value::as_str).filter(|p| !p.is_empty()).map(str::to_string) else { return };
    s["pc"] = json!(pc);
    let mut m = n0(obj(s, "seen").get(&pc));
    if let Some(Value::Array(ops)) = get(msg, "ops") {
        for o in ops {
            m = m.max(n0(get(o, "seq")));
        }
    }
    obj(s, "seen").insert(pc, num(m));
}

/// What the phone sends back: its whole syncable list and how far it has read the PC's changes.
pub fn authority(s: &Value, watch: &Value, phone: &Value) -> Value {
    let pc = s.get("pc").cloned().unwrap_or(Value::Null);
    let ack = get(s, "seen").and_then(|m| m.get(&str_of(Some(&pc)))).map(|v| js_number(v)).filter(|n| !n.is_nan() && *n != 0.0).unwrap_or(0.0);
    let items: Vec<Value> = watch.as_array().map(|a| a.iter().filter(|i| syncable(i)).map(clean_item).collect()).unwrap_or_default();
    let mut m = Map::new();
    m.insert("kind".into(), json!("watch"));
    m.insert("v".into(), json!(2));
    m.insert("from".into(), json!("phone"));
    m.insert("phone".into(), json!(if truthy(Some(phone)) { js_string(phone) } else { String::new() }));
    if let Some(p) = s.get("pc") {
        m.insert("pc".into(), p.clone());
    }
    m.insert("ack".into(), num(ack));
    if let Some(c) = s.get("clock") {
        m.insert("rev".into(), c.clone());
    }
    m.insert("items".into(), Value::Array(items));
    Value::Object(m)
}

// ---------- PC ----------

// ---- PC side: already ported in relay_common.rs (relay agent); these are thin Value wrappers, not a second port.

fn as_map(s: &mut Value) -> &mut Map<String, Value> {
    if !s.is_object() {
        *s = json!({});
    }
    s.as_object_mut().unwrap()
}

pub fn new_pc_sync(id: Value) -> Value {
    Value::Object(super::relay_common::new_pc_sync(&js_string(&id)))
}

/// The PC saved its list: queue every item that differs from the phone's last list. Returns whether anything was queued.
pub fn pc_local_changed(s: &mut Value, items: &Value) -> bool {
    super::relay_common::pc_local_changed(as_map(s), Some(items))
}

pub fn pc_outbox(s: &Value) -> Value {
    let empty = Map::new();
    super::relay_common::pc_outbox(s.as_object().unwrap_or(&empty))
}

/// The phone's list arrived. Returns `{add:[item], remove:[key], rename:[item]}` for the PC list.
pub fn pc_apply_authority(s: &mut Value, items: &Value, msg: &Value) -> Result<Value, String> {
    super::relay_common::pc_apply_authority(as_map(s), Some(items), Some(msg))
}
