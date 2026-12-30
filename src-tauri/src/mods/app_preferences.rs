//! Port of `app-preferences.cjs` (+ `rust-host/proxy/app-preferences.cjs`): `app:preferences`, `app:preferences-save`,
//! event `preferences:changed`. State building / patch checks / the atomic write are `penny_core::app_preferences`.
//! The shortcut migration needs `renderer/shortcut-model.mjs` (`defaults`, `stripReserved`, `validateBindings`). Its
//! SHORTCUTS list depends on the chart-library registrations, so `tools/gen-shortcut-table.mjs` dumps it (ids, labels, default
//! keys, allowReserved, RESERVED_KEYS, messages) into `src-tauri/gen/shortcut-table.json`, included here; the functions are
//! ported below and contract-checked against the .mjs. Messages are Korean: the Electron main process imported the .mjs
//! without localStorage, so `i18n.mjs` always picked Korean there.
//! Rust callers: `get()`, `save(patch)`, `on_change(f)` / `off_change(id)` (the object registerPreferences returned).
//! Differences: (1) start-up cases where the JS threw and the app failed to start (app-preferences.json or
//! install-language.json holding `null`, `shortcuts.nextSubTab` a non-array truthy value in a pre-v3 file, or both
//! validateBindings calls of the v2 step failing) start here with `{}` / `[]` / defaults instead.
//! (2) `pennyHadUserData` (main.cjs: hasExistingData(userData) before anything is written) is computed when this module
//! registers, unless main.rs sets it first with `set_had_user_data`.
#![allow(dead_code)] // pub API for later Rust callers (main.rs, toss-backend)
use super::main_locale::l;
use super::prefs_common::{arg, envelope, own_keys, truthy};
use crate::ipc::{wrap, Ctx, Router};
use penny_core::app_preferences::{self as core, PrefsError};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};

// ---------------- renderer/shortcut-model.mjs ----------------
#[derive(Deserialize)]
struct Action {
    id: String,
    label: String,
    keys: Vec<String>,
    #[serde(rename = "allowReserved")]
    allow_reserved: Vec<String>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Msgs {
    chord_type: String,
    chord_empty: String,
    chord_key: String,
    chord_mods: String,
    chord_system: String,
    not_object: String,
    keys_shape: String,
    reserved_suffix: String,
    dup_mid: String,
    dup_end: String,
}
#[derive(Deserialize)]
struct Table {
    shortcuts: Vec<Action>,
    reserved: Vec<String>,
    msgs: Msgs,
}
static TABLE: LazyLock<Table> = LazyLock::new(|| serde_json::from_str(include_str!("../../gen/shortcut-table.json")).expect("shortcut-table.json"));

const NAMED: [&str; 29] = [
    "MouseMiddle", "MouseBack", "MouseForward", "Space", "Enter", "Escape", "Tab", "Backspace", "Delete", "Insert", "Home", "End", "PageUp", "PageDown", "ArrowUp", "ArrowDown",
    "ArrowLeft", "ArrowRight", "/", "-", "=", "[", "]", "\\", ";", "'", ",", ".", "`",
];

fn plain_key(k: &str) -> bool {
    // /^([A-Z]|[0-9]|F([1-9]|1[0-9]|2[0-4]))$/
    let b = k.as_bytes();
    match b.len() {
        1 => b[0].is_ascii_uppercase() || b[0].is_ascii_digit(),
        2 => b[0] == b'F' && (b'1'..=b'9').contains(&b[1]),
        3 => b[0] == b'F' && ((b[1] == b'1' && b[2].is_ascii_digit()) || (b[1] == b'2' && (b'0'..=b'4').contains(&b[2]))),
        _ => false,
    }
}

/// `normalizeChord(value)`
pub fn normalize_chord(value: &Value) -> Result<String, String> {
    let m = &TABLE.msgs;
    let Value::String(s) = value else { return Err(m.chord_type.clone()) };
    if crate::jsutil::len16(s) > 70 {
        return Err(m.chord_type.clone());
    }
    let mut parts: Vec<&str> = s.split('+').map(penny_core::app_preferences::jsjson::trim).filter(|p| !p.is_empty()).collect();
    let Some(raw) = parts.pop() else { return Err(m.chord_empty.clone()) };
    let key = match raw {
        "Esc" => "Escape",
        "Spacebar" => "Space",
        k => k,
    };
    let base = if key.len() == 1 && key.as_bytes()[0].is_ascii_alphabetic() { key.to_ascii_uppercase() } else { key.to_string() };
    if !NAMED.contains(&base.as_str()) && !plain_key(&base) {
        return Err(m.chord_key.clone());
    }
    let uniq: HashSet<&&str> = parts.iter().collect();
    if parts.iter().any(|p| !["Ctrl", "Alt", "Shift"].contains(p)) || uniq.len() != parts.len() {
        return Err(m.chord_mods.clone());
    }
    let mut chord: Vec<&str> = ["Ctrl", "Alt", "Shift"].into_iter().filter(|p| parts.contains(p)).collect();
    chord.push(&base);
    let chord = chord.join("+");
    if ["Alt+F4", "Ctrl+Alt+Delete", "Alt+Tab", "Alt+Shift+Tab", "Ctrl+Escape", "Ctrl+Shift+Escape"].contains(&chord.as_str()) {
        return Err(m.chord_system.clone());
    }
    Ok(chord)
}

/// `isExtraShortcut(id)`: /^(ind|act)_[A-Za-z0-9:._-]{1,120}$/
pub fn is_extra_shortcut(id: &str) -> bool {
    let rest = id.strip_prefix("ind_").or_else(|| id.strip_prefix("act_"));
    rest.is_some_and(|r| (1..=120).contains(&r.len()) && r.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'.' | b'_' | b'-')))
}

/// `shortcutLabel(id)` as the main process sees it (shortcutNames is empty there).
fn shortcut_label(id: &str) -> String {
    if let Some(a) = TABLE.shortcuts.iter().find(|a| a.id == id) {
        if !a.label.is_empty() {
            return a.label.clone();
        }
    }
    if !is_extra_shortcut(id) {
        return id.to_string();
    }
    // id.replace(/^(ind_[a-z]:(script-)?|act_)/,'')
    if let Some(r) = id.strip_prefix("act_") {
        return r.to_string();
    }
    let b = id.as_bytes();
    if b.len() >= 6 && id.starts_with("ind_") && b[4].is_ascii_lowercase() && b[5] == b':' {
        let r = &id[6..];
        return r.strip_prefix("script-").unwrap_or(r).to_string();
    }
    id.to_string()
}

/// `defaults()`
pub fn defaults() -> Value {
    let mut m = Map::new();
    for a in &TABLE.shortcuts {
        m.insert(a.id.clone(), json!(a.keys));
    }
    Value::Object(m)
}

fn action(id: &str) -> Option<&'static Action> {
    TABLE.shortcuts.iter().find(|a| a.id == id)
}

/// `stripReserved(input)`
pub fn strip_reserved(input: &Value) -> Value {
    let Value::Object(m) = input else { return input.clone() };
    let out = m
        .iter()
        .map(|(id, keys)| {
            let allow: &[String] = action(id).map(|a| a.allow_reserved.as_slice()).unwrap_or(&[]);
            let v = match keys {
                Value::Array(list) => Value::Array(
                    list.iter()
                        .filter(|k| match normalize_chord(k) {
                            Ok(c) => !TABLE.reserved.contains(&c) || allow.contains(&c),
                            Err(_) => false,
                        })
                        .cloned()
                        .collect(),
                ),
                other => other.clone(),
            };
            (id.clone(), v)
        })
        .collect();
    Value::Object(out)
}

/// `validateBindings(input)`
pub fn validate_bindings(input: &Value) -> Result<Value, String> {
    let m = &TABLE.msgs;
    let Value::Object(inp) = input else { return Err(m.not_object.clone()) };
    let mut result = match defaults() {
        Value::Object(d) => d,
        _ => unreachable!(),
    };
    let mut used: HashMap<String, String> = HashMap::new();
    let extra: Vec<String> = inp.keys().filter(|k| is_extra_shortcut(k)).cloned().collect();
    let mut list: Vec<(String, String, Vec<String>, &[String])> = TABLE.shortcuts.iter().map(|a| (a.id.clone(), a.label.clone(), a.keys.clone(), a.allow_reserved.as_slice())).collect();
    for id in &extra {
        list.push((id.clone(), shortcut_label(id), vec![], &[]));
    }
    for (id, label, dflt, allow) in list {
        // input[action.id] ?? action.keys
        let keys = match inp.get(&id) {
            None | Some(Value::Null) => dflt.iter().map(|k| Value::String(k.clone())).collect(),
            Some(Value::Array(a)) if a.len() <= 2 => a.clone(),
            Some(_) => return Err(m.keys_shape.clone()),
        };
        let mut norm: Vec<String> = Vec::new();
        for k in &keys {
            let c = normalize_chord(k)?;
            if !norm.contains(&c) {
                norm.push(c);
            }
        }
        result.insert(id.clone(), json!(norm));
        for key in &norm {
            if TABLE.reserved.contains(key) && !allow.contains(key) {
                return Err(format!("{key}{}", m.reserved_suffix));
            }
            if let Some(owner) = used.get(key) {
                return Err(format!("{key}{}{owner}{}", m.dup_mid, m.dup_end));
            }
            used.insert(key.clone(), label.clone());
        }
    }
    for id in &extra {
        if result.get(id).and_then(|v| v.as_array()).is_some_and(|a| a.is_empty()) {
            result.shift_remove(id);
        }
    }
    Ok(Value::Object(result))
}

fn flat_keys(sc: &Value) -> HashSet<String> {
    let mut s = HashSet::new();
    if let Value::Object(m) = sc {
        for v in m.values() {
            match v {
                Value::Array(a) => a.iter().for_each(|k| {
                    if let Some(k) = k.as_str() {
                        s.insert(k.to_string());
                    }
                }),
                Value::String(k) => {
                    s.insert(k.clone());
                }
                _ => {}
            }
        }
    }
    s
}

fn is_empty_keys(v: Option<&Value>) -> bool {
    // !(shortcuts[id]||[]).length
    match v {
        None | Some(Value::Null) => true,
        Some(Value::Array(a)) => a.is_empty(),
        Some(Value::String(s)) => s.is_empty(),
        _ => true,
    }
}

/// Gives the default keys of `ids` to actions that have none, when none of those keys is used yet.
fn fill_free(shortcuts: &mut Value, ids: &[String]) {
    let fresh = defaults();
    let mut used = flat_keys(shortcuts);
    let Value::Object(sc) = shortcuts else { return };
    for id in ids {
        let keys: Vec<String> = fresh.get(id).and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|k| k.as_str().map(String::from)).collect()).unwrap_or_default();
        if !keys.is_empty() && is_empty_keys(sc.get(id)) && keys.iter().all(|k| !used.contains(k)) {
            sc.insert(id.clone(), json!(keys));
            used.extend(keys);
        }
    }
}

/// The shortcut migration of registerPreferences (v2 .. v7).
pub fn migrate_shortcuts(saved: &Value) -> Value {
    let get = |k: &str| saved.as_object().and_then(|m| m.get(k));
    let sv = get("shortcutsVersion");
    let one = json!(1);
    let ver = core::jsjson::to_number(Some(if truthy(sv) { sv.unwrap() } else { &one }));
    let has = truthy(get("shortcuts"));
    let mut saved_sc = get("shortcuts").cloned();
    if ver < 3.0 && has {
        if let Some(Value::Object(s)) = saved_sc.as_mut() {
            let filt = |v: Option<&Value>, drop: &str| -> Value {
                match v {
                    Some(Value::Array(a)) => Value::Array(a.iter().filter(|k| k.as_str() != Some(drop)).cloned().collect()),
                    _ => json!([]),
                }
            };
            let n = filt(s.get("nextSubTab"), "Tab");
            s.insert("nextSubTab".into(), n);
            let p = filt(s.get("previousSubTab"), "Shift+Tab");
            s.insert("previousSubTab".into(), p);
            s.insert("nextTab".into(), json!(["Tab"]));
            s.insert("previousTab".into(), json!(["Shift+Tab"]));
        }
    }
    if ver < 4.0 && has {
        if let Some(Value::Object(s)) = saved_sc.as_mut() {
            s.insert("search".into(), json!(["Q"]));
        }
    }
    let (v5, v6) = (ver < 5.0 && has, ver < 6.0 && has);
    if has {
        saved_sc = saved_sc.map(|s| strip_reserved(&s));
    }
    let input = if truthy(saved_sc.as_ref()) { saved_sc.clone().unwrap() } else { defaults() };
    let mut shortcuts = validate_bindings(&input).unwrap_or_else(|_| defaults());
    if v6 && !flat_keys(&shortcuts).contains("Space") {
        if let Value::Object(sc) = &mut shortcuts {
            let mut keys = vec![json!("Space")];
            if let Some(Value::Array(a)) = sc.get("maximize") {
                keys.extend(a.iter().filter(|k| k.as_str() != Some("Space")).cloned());
            }
            keys.truncate(2);
            sc.insert("maximize".into(), Value::Array(keys));
        }
    }
    if v5 {
        let ids: Vec<String> = ["maximize", "restore", "nextTab", "previousTab", "nextSubTab", "previousSubTab"].iter().map(|s| s.to_string()).collect();
        fill_free(&mut shortcuts, &ids);
    }
    if ver < 3.0 && has {
        let ids: Vec<String> = TABLE.shortcuts.iter().map(|a| a.id.clone()).collect();
        fill_free(&mut shortcuts, &ids);
        shortcuts = validate_bindings(&shortcuts).or_else(|_| validate_bindings(saved_sc.as_ref().unwrap_or(&Value::Null))).unwrap_or_else(|_| defaults());
    }
    if ver < 7.0 && has {
        alt_to_shift(&mut shortcuts);
    }
    shortcuts
}

/// v7: Alt alone opens the radial menu, so the former default keys that held Alt move to Shift (Alt+T -> Shift+T; Ctrl+Alt+1 and
/// Alt+Shift+R -> Ctrl+Shift). Only a key that sits on its own action moves, and only to a free key: keys the user chose stay.
fn alt_to_shift(shortcuts: &mut Value) {
    let mut used = flat_keys(shortcuts);
    let Value::Object(sc) = shortcuts else { return };
    for a in &TABLE.shortcuts {
        let Some(Value::Array(keys)) = sc.get_mut(&a.id) else { continue };
        for k in keys.iter_mut() {
            let Some(new) = k.as_str().and_then(without_alt) else { continue };
            if a.keys.contains(&new) && !used.contains(&new) {
                used.insert(new.clone());
                *k = json!(new);
            }
        }
    }
}
fn without_alt(chord: &str) -> Option<String> {
    for (old, new) in [("Ctrl+Alt+", "Ctrl+Shift+"), ("Alt+Shift+", "Ctrl+Shift+"), ("Alt+", "Shift+")] {
        if let Some(key) = chord.strip_prefix(old) {
            return Some(format!("{new}{key}"));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn former_alt_defaults_move_to_shift() {
        let saved = |v: i32| json!({"shortcutsVersion": v, "shortcuts": {"draw_trend-line": ["Alt+T"], "fitView": ["Alt+Shift+R", "Shift+MouseMiddle"],
            "layout_1x1": ["Ctrl+Alt+1"], "maximize": ["Space", "Alt+Enter"], "zoomOut": ["Alt+-"], "undo": ["Alt+K"], "draw_text": ["F9"], "rename": ["Shift+H"],
            "draw_horizontal-line": ["Alt+H"], "ind_a:x": ["Alt+X"], "alerts": []}});
        let m = migrate_shortcuts(&saved(6));
        assert_eq!(m["draw_trend-line"], json!(["Shift+T"]));
        assert_eq!(m["fitView"], json!(["Ctrl+Shift+R", "Shift+MouseMiddle"]));
        assert_eq!(m["layout_1x1"], json!(["Ctrl+Shift+1"]));
        assert_eq!(m["maximize"], json!(["Space", "Shift+Enter"]));
        assert_eq!(m["zoomOut"], json!(["Shift+-"]));
        // the user's own choices stay, and a taken key is not taken away
        assert_eq!((&m["undo"], &m["draw_text"], &m["ind_a:x"]), (&json!(["Alt+K"]), &json!(["F9"]), &json!(["Alt+X"])));
        assert_eq!((&m["draw_horizontal-line"], &m["rename"]), (&json!(["Alt+H"]), &json!(["Shift+H"])));
        // once only
        assert_eq!(migrate_shortcuts(&saved(7))["draw_trend-line"], json!(["Alt+T"]));
        assert!(!flat_keys(&defaults()).iter().any(|k| k.contains("Alt+")));
        assert!(validate_bindings(&m).is_ok());
    }
}

// ---------------- the preferences object ----------------
struct State {
    state: Mutex<Value>,
    file: PathBuf,
    ctx: Arc<Ctx>,
}
static ST: OnceLock<State> = OnceLock::new();
type Listener = Arc<dyn Fn(&Value) + Send + Sync>;
static LISTENERS: Mutex<Vec<(u64, Listener)>> = Mutex::new(Vec::new());
static NEXT_ID: AtomicU64 = AtomicU64::new(1);
static HAD_USER_DATA: OnceLock<bool> = OnceLock::new();

/// main.cjs `app.pennyHadUserData`: call before any module writes into userData (else computed at register).
pub fn set_had_user_data(v: bool) {
    let _ = HAD_USER_DATA.set(v);
}

fn perr(e: PrefsError) -> String {
    match e {
        PrefsError::Key(k) => l(k),
        PrefsError::Text(t) => t,
    }
}

/// `get()`: a copy of the state (setupId is left out when the JS has it as undefined).
pub fn get() -> Value {
    ST.get().map(|s| s.state.lock().unwrap().clone()).unwrap_or(Value::Null)
}

/// The state as the renderer receives it. The JS state keeps `setupId: undefined`; the IPC codec (rust-host/codec.cjs)
/// drops undefined members like JSON, so the key is simply absent, as it was through the sidecar.
fn for_ipc(v: Value) -> Value {
    wrap(v)
}

/// `save(patch)` for Rust callers.
pub fn save(patch: &Value) -> Result<Value, String> {
    let keys: Vec<String> = patch.as_object().map(|m| m.keys().cloned().collect()).unwrap_or_default();
    save_keys(patch, &keys)
}

fn save_keys(patch: &Value, keys: &[String]) -> Result<Value, String> {
    let st = ST.get().ok_or("preferences not loaded")?;
    let out = {
        let mut state = st.state.lock().unwrap();
        let mut next = core::stage_save(&state, patch, keys).map_err(perr)?;
        let has_sc = keys.iter().any(|k| k == "shortcuts") || patch.get("shortcuts").is_some();
        if has_sc {
            let sc = validate_bindings(patch.get("shortcuts").unwrap_or(&Value::Null))?;
            if let Value::Object(m) = &mut next {
                m.insert("shortcuts".into(), sc);
            }
        }
        core::commit(&st.file.to_string_lossy(), &next).map_err(perr)?;
        *state = next.clone();
        next
    };
    st.ctx.emit_all("preferences:changed", vec![for_ipc(out.clone())]);
    let ls: Vec<Listener> = LISTENERS.lock().unwrap().iter().map(|(_, f)| f.clone()).collect();
    for f in ls {
        f(&out);
    }
    Ok(out)
}

/// `onChange(fn)`: returns an id for `off_change`.
pub fn on_change(f: impl Fn(&Value) + Send + Sync + 'static) -> u64 {
    let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
    LISTENERS.lock().unwrap().push((id, Arc::new(f)));
    id
}
pub fn off_change(id: u64) {
    LISTENERS.lock().unwrap().retain(|(i, _)| *i != id);
}

fn load(ctx: &Arc<Ctx>) -> State {
    let file = ctx.user_data.join("app-preferences.json");
    let had = *HAD_USER_DATA.get_or_init(|| penny_core::history_location::has_existing_data(&ctx.user_data.to_string_lossy()));
    let mut saved = core::read_saved(&file.to_string_lossy());
    if saved.is_null() {
        saved = json!({});
    }
    let shortcuts = migrate_shortcuts(&saved);
    let inst_file = super::prefs_common::resources_path().join("install-language.json");
    let mut installed = core::read_installed(Some(&inst_file.to_string_lossy()));
    if installed.is_null() {
        installed = json!({});
    }
    let verify = std::env::args().any(|a| a.starts_with("--verify") || a.starts_with("--smoke-test"));
    let state = core::build_state(&saved, &installed, had || verify, shortcuts).unwrap_or(Value::Null);
    State { state: Mutex::new(state), file, ctx: ctx.clone() }
}

pub fn register(r: &mut Router, ctx: &Arc<Ctx>) {
    let _ = ST.set(load(ctx));
    // handle(name, fn): fn(payload||{}), {ok:true,data} / {ok:false,error:{message}}
    r.handle("app:preferences", |_c| async move { Ok(envelope(Ok(for_ipc(get())))) });
    r.handle("app:preferences-save", |c| async move {
        let raw = c.args.first().filter(|v| !crate::ipc::is_undef(v));
        let p = arg(&c.args, 0);
        let (patch, keys) = if truthy(p.as_ref()) { (p.unwrap(), own_keys(raw)) } else { (json!({}), vec![]) };
        Ok(envelope(save_keys(&patch, &keys).map(for_ipc)))
    });
    // contract harness only: the ported shortcut-model functions, compared with the .mjs
    if ctx.app.is_none() {
        r.handle("__test:shortcut-model", |c| async move {
            let op = c.arg(0).as_str().unwrap_or("").to_string();
            let v = arg(&c.args, 1).unwrap_or(Value::Null);
            let res = match op.as_str() {
                "defaults" => Ok(defaults()),
                "normalizeChord" => normalize_chord(&v).map(Value::String),
                "stripReserved" => Ok(strip_reserved(&v)),
                "validateBindings" => validate_bindings(&v),
                "migrate" => Ok(migrate_shortcuts(&v)),
                _ => Err("unknown op".into()),
            };
            Ok(match res {
                Ok(v) => json!({"ok": true, "value": wrap(v)}),
                Err(e) => json!({"ok": false, "error": e}),
            })
        });
    }
}
