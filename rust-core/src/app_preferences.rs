//! Port of app-preferences.cjs: reading app-preferences.json / install-language.json, building the state object,
//! validating a save patch and the atomic pretty-JSON write. The shortcut migration (it needs renderer/shortcut-model.mjs,
//! which depends on the chart libraries) and the ipcMain / BrowserWindow glue stay in rust-host/proxy/app-preferences.cjs.
use serde_json::{Map, Value};
use std::path::Path;

#[path = "prefs_jsjson.rs"]
pub mod jsjson;
use jsjson as js;

/// The JS builds the message with L10N('en103.main.prefs.values'); the proxy localizes the key.
pub const E_VALUES: &str = "en103.main.prefs.values";

#[derive(Debug, Clone, PartialEq)]
pub enum PrefsError { Key(&'static str), Text(String) }
type R<T> = Result<T, PrefsError>;

/// `try{saved=JSON.parse(fs.readFileSync(file,'utf8'));}catch{}` with saved = {} (an unreadable file is kept as `.bad`: user_json.rs).
pub fn read_saved(file: &str) -> Value { crate::user_json::read(Path::new(file)).unwrap_or_else(|| Value::Object(Map::new())) }

/// install-language.json from process.resourcesPath (None when that path is unknown).
pub fn read_installed(file: Option<&str>) -> Value {
    file.and_then(|f| js::read_json(Path::new(f))).unwrap_or_else(|| Value::Object(Map::new()))
}

fn en_ko(v: Option<&Value>) -> Value { Value::String(if js::is_str(v, "en") { "en" } else { "ko" }.into()) }
fn not_false(v: Option<&Value>) -> Value { Value::Bool(!matches!(v, Some(Value::Bool(false)))) }

/// The `state` literal of registerPreferences. `shortcuts` is what the JS migration computed.
pub fn build_state(saved: &Value, installed: &Value, skip_first_run: bool, shortcuts: Value) -> R<Value> {
    if installed.is_null() { return Err(PrefsError::Text("Cannot read properties of null (reading 'uiSetupVersion')".into())); }
    if saved.is_null() { return Err(PrefsError::Text("Cannot read properties of null (reading 'setupId')".into())); }
    let (s, i) = (|k: &str| js::get(saved, k), |k: &str| js::get(installed, k));
    let install_choice = js::is_num(i("uiSetupVersion"), 1.0) && !js::strict_eq(i("setupId"), s("setupId"));
    let mut m = Map::new();
    m.insert("version".into(), js::num(1.0));
    m.insert("language".into(), if install_choice { en_ko(i("language")) } else { en_ko(s("language")) });
    m.insert("style".into(), Value::String(if js::is_str(s("style"), "light") { "light" } else { "dark" }.into()));
    let start = if install_choice { i("startMode") } else { s("startMode") };
    m.insert("startMode".into(), Value::String(if js::is_str(start, "starter") { "starter" } else { "basic" }.into()));
    m.insert("uiSetupVersion".into(), js::num(if install_choice || js::is_num(s("uiSetupVersion"), 1.0) || skip_first_run { 1.0 } else { 0.0 }));
    if let Some(id) = if install_choice { i("setupId") } else { s("setupId") } { m.insert("setupId".into(), id.clone()); }
    m.insert("backgroundOnClose".into(), not_false(s("backgroundOnClose")));
    let ver = { let v = s("closeChoiceVersion"); js::to_number(Some(&if js::truthy(v) { v.unwrap().clone() } else { js::num(1.0) })) };
    let choice = match s("closeChoice") { Some(Value::String(c)) if ver >= 2.0 && ["ask", "background", "quit"].contains(&c.as_str()) => c.clone(), _ => "ask".into() };
    m.insert("closeChoice".into(), Value::String(choice));
    m.insert("closeChoiceVersion".into(), js::num(2.0));
    for k in ["desktopNotifications", "backgroundRenderSleep", "backgroundReleaseGpu", "compassRefresh"] { m.insert(k.into(), not_false(s(k))); }
    // 4.0.10: 증시나침반 background preparation, off unless turned on
    m.insert("compassPrefetch".into(), Value::Bool(matches!(s("compassPrefetch"), Some(Value::Bool(true)))));
    m.insert("shortcuts".into(), shortcuts);
    m.insert("shortcutsVersion".into(), js::num(7.0));
    Ok(Value::Object(m))
}

/// `save(patch)` up to (not including) the shortcuts check: returns `next`. `keys` are the patch's own keys
/// (Object.hasOwn also sees keys whose value is undefined, which JSON drops).
pub fn stage_save(state: &Value, patch: &Value, keys: &[String]) -> R<Value> {
    let mut next = state.as_object().cloned().unwrap_or_default();
    let has = |k: &str| keys.iter().any(|x| x == k) || js::get(patch, k).is_some();
    let p = |k: &str| js::get(patch, k);
    let one_of = |v: Option<&Value>, list: &[&str]| matches!(v, Some(Value::String(s)) if list.contains(&s.as_str()));
    if has("startMode") { if !one_of(p("startMode"), &["basic", "starter"]) { return Err(PrefsError::Text("Invalid start mode".into())); } next.insert("startMode".into(), p("startMode").unwrap().clone()); }
    if has("style") { if !one_of(p("style"), &["dark", "light"]) { return Err(PrefsError::Text("Invalid style".into())); } next.insert("style".into(), p("style").unwrap().clone()); }
    if js::is_num(p("uiSetupVersion"), 1.0) { next.insert("uiSetupVersion".into(), js::num(1.0)); }
    if has("language") { if !one_of(p("language"), &["ko", "en"]) { return Err(PrefsError::Text("Invalid language".into())); } next.insert("language".into(), p("language").unwrap().clone()); }
    for k in ["backgroundOnClose", "desktopNotifications", "backgroundRenderSleep", "backgroundReleaseGpu", "compassRefresh", "compassPrefetch"] {
        if has(k) { match p(k) { Some(b @ Value::Bool(_)) => { next.insert(k.into(), b.clone()); } _ => return Err(PrefsError::Key(E_VALUES)) } }
    }
    if has("closeChoice") { if !one_of(p("closeChoice"), &["ask", "background", "quit"]) { return Err(PrefsError::Key(E_VALUES)); } next.insert("closeChoice".into(), p("closeChoice").unwrap().clone()); }
    Ok(Value::Object(next))
}

/// writeFileSync(file + '.tmp', JSON.stringify(next, null, 2)); renameSync.
pub fn commit(file: &str, next: &Value) -> R<()> {
    let tmp = format!("{}.tmp", file);
    crate::user_json::before_replace(Path::new(file)).map_err(|e| PrefsError::Text(e.to_string()))?;
    js::write_atomic(Path::new(file), Path::new(&tmp), &js::stringify(next, 2)).map_err(PrefsError::Text)
}
