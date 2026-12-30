//! Port of layout-store.cjs: validate / createStore (the dialogs and IPC registration stay in rust-host/proxy/layout-store.cjs).
//! Errors that the JS builds from L("ui.xxx") are returned as `LayoutError::Key` so the proxy can localize them.
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};

#[path = "prefs_jsjson.rs"]
pub mod jsjson;
use jsjson as js;

pub const E_SHAPE: &str = "ui.9848d0134424";
pub const E_BIG: &str = "ui.a7698670769d";
pub const E_TAB: &str = "ui.63804b6adc53";
pub const E_ACTIVE: &str = "ui.21a614d1d32b";
pub const E_NAME: &str = "ui.0fb92c139d4c";
pub const E_MAX: &str = "ui.eb36f113de82";
pub const E_NO_ITEM: &str = "ui.43378b4518d8";
pub const E_FORMAT: &str = "ui.8d59f98264a9";

#[derive(Debug, Clone, PartialEq)]
pub enum LayoutError { Key(&'static str), Text(String) }
type R<T> = Result<T, LayoutError>;

const MODES: [&str; 12] = ["sample", "free", "toss", "kis", "kiwoom", "ls", "meritz", "daishin", "kb", "btc", "crypto_upbit", "crypto_binance"];
const MAX_BYTES: usize = 8 * 1024 * 1024;

fn valid_id(s: &str) -> bool { !s.is_empty() && s.len() <= 80 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') }

/// validate(state): the same checks in the same order; returns a copy.
pub fn validate(state: Option<&Value>) -> R<Value> { check(state)?; Ok(state.cloned().unwrap_or(Value::Null)) }

/// The checks of validate without the copy.
pub fn check(state: Option<&Value>) -> R<()> {
    let shape = || LayoutError::Key(E_SHAPE);
    let state = state.filter(|s| js::truthy(Some(s))).ok_or_else(shape)?;
    let tabs = match js::get(state, "tabs") { Some(Value::Array(t)) if js::is_num(js::get(state, "version"), 1.0) && (1..=12).contains(&t.len()) => t, _ => return Err(shape()) };
    if js::stringify_len(state) > MAX_BYTES { return Err(LayoutError::Key(E_BIG)); }
    let mut ids: Vec<&str> = Vec::new();
    for t in tabs {
        if t.is_null() { return Err(LayoutError::Text("Cannot read properties of null (reading 'id')".into())); }
        let id = match js::get(t, "id") { Some(Value::String(s)) if valid_id(s) && !ids.contains(&s.as_str()) => s.as_str(), _ => return Err(LayoutError::Key(E_TAB)) };
        let mode_ok = matches!(js::get(t, "mode"), Some(Value::String(m)) if MODES.contains(&m.as_str()));
        let panes_ok = matches!(js::get(t, "workspace").and_then(|w| js::get(w, "panes")), Some(Value::Array(p)) if (1..=12).contains(&p.len()));
        if !mode_ok || !panes_ok { return Err(LayoutError::Key(E_TAB)); }
        ids.push(id);
    }
    match js::get(state, "active") { Some(Value::String(a)) if ids.contains(&a.as_str()) => {} _ => return Err(LayoutError::Key(E_ACTIVE)) }
    Ok(())
}

#[derive(Debug, Clone)]
struct Data { current: Value, named: Vec<Value> }
impl Data {
    fn empty() -> Data { Data { current: Value::Null, named: vec![] } }
    /// JSON.stringify of the whole store object, built from the pieces (no copy of the states)
    fn text(&self) -> String {
        let named: Vec<String> = self.named.iter().map(|x| js::stringify(x, 0)).collect();
        format!("{{\"version\":1,\"current\":{},\"named\":[{}]}}", js::stringify(&self.current, 0), named.join(","))
    }
    fn to_value(&self) -> Value {
        let mut m = Map::new();
        m.insert("version".into(), js::num(1.0)); m.insert("current".into(), self.current.clone()); m.insert("named".into(), Value::Array(self.named.clone()));
        Value::Object(m)
    }
}

/// The constructor's try { ... } catch {}: any failure while reading leaves the empty default. Not in the JS: the refused
/// file is kept as `desktop-layout.json.bad`, and half an emoji in a name no longer refuses it (user_json.rs).
fn load(read: &Value) -> Result<Data, ()> {
    let (cur, named) = match read { Value::Null => return Err(()), _ => (js::get(read, "current"), js::get(read, "named")) };
    let current = if js::truthy(cur) { validate(cur).map_err(|_| ())? } else { Value::Null };
    let list: Vec<Value> = if !js::truthy(named) { vec![] } else { match named { Some(Value::Array(a)) => a.clone(), _ => return Err(()) } };
    let mut out = Vec::new();
    for x in list.into_iter().filter(|x| js::truthy(Some(x)) && matches!(js::get(x, "name"), Some(Value::String(_)))).take(30) {
        let mut m = x.as_object().cloned().unwrap_or_default();
        let st = validate(m.get("state")).map_err(|_| ())?;
        m.insert("state".into(), st);
        out.push(Value::Object(m));
    }
    Ok(Data { current, named: out })
}

pub struct Store { file: PathBuf, data: Data }

impl Store {
    pub fn new(file: &str) -> Store {
        let data = crate::user_json::read_with(Path::new(file), |v| load(&v).ok()).unwrap_or_else(Data::empty);
        Store { file: PathBuf::from(file), data }
    }
    pub fn get(&self) -> Value { self.data.to_value() }

    /// Writes self.data (already updated by the caller, who restores the old value on Err).
    fn write_out(&self) -> R<()> {
        let text = self.data.text();
        if let Some(dir) = self.file.parent() { if !dir.as_os_str().is_empty() { std::fs::create_dir_all(dir).map_err(|e| LayoutError::Text(e.to_string()))?; } }
        let mut tmp = self.file.clone().into_os_string(); tmp.push(".tmp");
        crate::user_json::before_replace(&self.file).map_err(|e| LayoutError::Text(e.to_string()))?;
        js::write_atomic(&self.file, Path::new(&tmp), &text).map_err(LayoutError::Text)
    }
    pub fn text(&self) -> String { self.data.text() }

    /// save(state): the new current replaces the old one only when the file was written.
    pub fn save(&mut self, state: Value) -> R<()> {
        check(Some(&state))?;
        let prev = std::mem::replace(&mut self.data.current, state);
        if let Err(e) = self.write_out() { self.data.current = prev; return Err(e); }
        Ok(())
    }

    pub fn put(&mut self, mut payload: Value) -> R<()> {
        let raw = js::get(&payload, "name");
        let name = if js::truthy(raw) { js::slice_utf16(js::trim(&js::to_js_string(raw.unwrap())), 60) } else { String::new() };
        if name.is_empty() { return Err(LayoutError::Key(E_NAME)); }
        let old = self.data.named.iter().find(|x| js::is_str(js::get(x, "name"), &name));
        if old.is_none() && self.data.named.len() >= 30 { return Err(LayoutError::Key(E_MAX)); }
        let old_id = old.and_then(|o| js::get(o, "id")).filter(|v| js::truthy(Some(v))).cloned();
        let old_ptr = old.map(|o| o as *const Value);
        let id = old_id.clone().unwrap_or_else(|| Value::String(js::random_uuid()));
        check(js::get(&payload, "state"))?;
        let state = payload.as_object_mut().and_then(|m| m.remove("state")).unwrap_or(Value::Null);
        let mut m = Map::new();
        m.insert("id".into(), id.clone()); m.insert("name".into(), Value::String(name)); m.insert("state".into(), state); m.insert("savedAt".into(), Value::String(js::iso_now()));
        let next_item = Value::Object(m);
        let mut named: Vec<Value> = Vec::new();
        for x in &self.data.named {
            // x.id !== next.id; an object id is identical only to the very entry it came from
            let same = if matches!(id, Value::Object(_) | Value::Array(_)) { Some(x as *const Value) == old_ptr } else { js::strict_eq(js::get(x, "id"), Some(&id)) };
            if !same { named.push(x.clone()); }
        }
        named.push(next_item);
        let prev = std::mem::replace(&mut self.data.named, named);
        if let Err(e) = self.write_out() { self.data.named = prev; return Err(e); }
        Ok(())
    }

    pub fn remove(&mut self, id: Option<&Value>) -> R<()> {
        let named = self.data.named.iter().filter(|x| !js::strict_eq(js::get(x, "id"), id)).cloned().collect();
        let prev = std::mem::replace(&mut self.data.named, named);
        if let Err(e) = self.write_out() { self.data.named = prev; return Err(e); }
        Ok(())
    }

    /// The export half of layout:export: (suggested name, pretty file text).
    pub fn export_item(&self, id: Option<&Value>) -> R<(String, String)> {
        let item = self.data.named.iter().find(|x| js::strict_eq(js::get(x, "id"), id)).ok_or(LayoutError::Key(E_NO_ITEM))?;
        let name = js::get(item, "name").and_then(|n| n.as_str()).unwrap_or("").to_string();
        let mut m = Map::new();
        m.insert("format".into(), "penny-chart-layout".into()); m.insert("version".into(), js::num(1.0));
        m.insert("name".into(), Value::String(name.clone())); m.insert("state".into(), js::get(item, "state").cloned().unwrap_or(Value::Null));
        Ok((name, js::stringify(&Value::Object(m), 2)))
    }

    /// The import half of layout:import, after the file was read and parsed: checks the format, then store.put.
    pub fn import_put(&mut self, data: Value) -> R<()> {
        if data.is_null() { return Err(LayoutError::Text("Cannot read properties of null (reading 'format')".into())); }
        if !js::is_str(js::get(&data, "format"), "penny-chart-layout") || !js::is_num(js::get(&data, "version"), 1.0) { return Err(LayoutError::Key(E_FORMAT)); }
        check(js::get(&data, "state"))?;
        let state = js::get(&data, "state").cloned().unwrap_or(Value::Null);
        let mut p = Map::new();
        if let Some(n) = js::get(&data, "name") { p.insert("name".into(), n.clone()); }
        p.insert("state".into(), state);
        self.put(Value::Object(p))
    }
}
