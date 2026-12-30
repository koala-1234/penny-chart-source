//! Port of bundle-files.cjs (settings bundle: collectFiles, mergeInto, applyPendingFiles and the staging helpers).
//! The bundle is plain JSON (no compression, no header); the file list and per-file drop keys are the DROP table of the JS.
//! Credential fields are removed with the credential-policy.cjs rules, so a bundle never carries keys or passwords.
use serde_json::{Map, Value};
use std::fs;
use std::path::Path;

#[path = "logs_jsjson.rs"]
mod jsjson;

pub const PENDING: &str = "bundle-pending.json";

/// Same order as Object.keys(DROP) in the JS: it is the order of the keys in the collected object.
const DROP: &[(&str, &[&str])] = &[
    ("app-preferences.json", &["shortcuts", "version"]),
    ("presentation-settings.json", &["customTabs", "version"]),
    ("settings.json", &["mockMode", "windowBounds", "chartLibraryVersion"]),
    ("ai-settings.json", &[]), ("grok-settings.json", &[]), ("broker-settings.json", &[]), ("alpaca.json", &[]),
    ("fmp-settings.json", &[]), ("sec-settings.json", &[]), ("dart-settings.json", &[]), ("financial-settings.json", &[]),
    ("discord-settings.json", &[]), ("update-prefs.json", &["skippedVersion"]),
    ("download-selection.json", &[]), ("record-folder.json", &[]), ("data-folders.json", &[]),
];

pub fn files() -> Vec<&'static str> { DROP.iter().map(|d| d.0).collect() }
fn drop_keys(name: &str) -> &'static [&'static str] { DROP.iter().find(|d| d.0 == name).map(|d| d.1).unwrap_or(&[]) }

/// credential-policy.cjs credentialField: /(secret|token|password|encrypted|webhook|clientid|accountseq|api.?key|appkey|accesskey|privatekey|keyid|accountnumber)/i
pub fn credential_field(k: &str) -> bool {
    let l = k.to_ascii_lowercase();
    const WORDS: [&str; 11] = ["secret", "token", "password", "encrypted", "webhook", "clientid", "accountseq", "appkey", "accesskey", "privatekey", "keyid"];
    if WORDS.iter().any(|w| l.contains(w)) || l.contains("accountnumber") { return true; }
    let mut from = 0;
    while let Some(p) = l[from..].find("api") {
        let rest = &l[from + p + 3..];
        if rest.starts_with("key") { return true; }
        // `.?` is one UTF-16 unit that is not a line terminator
        let mut it = rest.chars();
        if let Some(c) = it.next() {
            if c.len_utf16() == 1 && !matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}') && it.as_str().starts_with("key") { return true; }
        }
        from += p + 1;
    }
    false
}

pub fn sanitize(value: &Value, key: &str) -> Value {
    if credential_field(key) { return if value.is_boolean() { Value::Bool(false) } else { Value::String(String::new()) }; }
    match value {
        Value::String(s) if s.starts_with("enc:") => Value::String(String::new()),
        Value::Array(a) => Value::Array(a.iter().map(|v| sanitize(v, "")).collect()),
        Value::Object(m) => {
            if m.contains_key("$openalgoSecret") { return Value::String(String::new()); }
            Value::Object(m.iter().map(|(k, v)| (k.clone(), sanitize(v, k))).collect())
        }
        other => other.clone(),
    }
}

fn strip(v: Value) -> Value {
    match v {
        Value::Object(m) => Value::Object(m.into_iter().filter(|(k, _)| !credential_field(k)).map(|(k, x)| (k, strip(x))).collect()),
        other => other,
    }
}

/// readFileSync(utf8) + JSON.parse; None on any failure (the JS returns null).
pub fn read_json(file: &Path) -> Option<Value> {
    let bytes = fs::read(file).ok()?;
    crate::user_json::parse(&String::from_utf8_lossy(&bytes)).ok()
}

fn is_obj(v: &Value) -> bool { v.is_object() }
/// JS truthiness of a parsed JSON value.
fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0 && !f.is_nan()).unwrap_or(true),
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

pub fn collect_files(root: &Path) -> Value {
    let mut out = Map::new();
    for name in files() {
        let Some(value) = read_json(&root.join(name)) else { continue };
        if !is_obj(&value) { continue; }
        let mut clean = sanitize(&value, "");
        if let Value::Object(m) = &mut clean { for k in drop_keys(name) { m.shift_remove(*k); } }
        out.insert(name.to_string(), strip(clean));
    }
    Value::Object(out)
}

/// Names Object.prototype already has: `k in out` is true for them in the JS even when the object has no such own key.
fn proto_name(k: &str) -> bool {
    matches!(k, "constructor" | "__defineGetter__" | "__defineSetter__" | "hasOwnProperty" | "__lookupGetter__" | "__lookupSetter__" | "isPrototypeOf" | "propertyIsEnumerable" | "toString" | "valueOf" | "toLocaleString" | "__proto__")
}

/// replace: incoming wins; merge: only fills what is missing. Credential fields always stay as they are.
pub fn merge_into(current: &Value, incoming: &Value, replace: bool) -> Value {
    let mut out = match current { Value::Object(m) => m.clone(), _ => Map::new() };
    if let Value::Object(inc) = incoming {
        for (k, v) in inc {
            if credential_field(k) { continue; }
            let own = out.contains_key(k);
            // out['__proto__'] = v would set the prototype in the JS (no own key appears); the other prototype names count as present
            if !own && k == "__proto__" { continue; }
            if is_obj(v) && own && is_obj(&out[k]) {
                let merged = merge_into(&out[k], v, replace);
                out.insert(k.clone(), merged);
            } else if replace || !(own || proto_name(k)) {
                out.insert(k.clone(), v.clone());
            }
        }
    }
    Value::Object(out)
}

/// path.isAbsolute (win32 rules, what Node applies on the user's PC) + existsSync + isDirectory
fn folder_ok(v: Option<&Value>) -> bool {
    let Some(Value::String(p)) = v else { return false };
    let b: Vec<char> = p.chars().collect();
    let sep = |c: char| c == '/' || c == '\\';
    let abs = b.first().map(|c| sep(*c)).unwrap_or(false) || (b.len() > 2 && b[0].is_ascii_alphabetic() && b[1] == ':' && sep(b[2]));
    abs && Path::new(p).is_dir()
}

fn write_replace(file: &Path, text: &str) -> std::io::Result<()> {
    let tmp = format!("{}.import", file.display());
    fs::write(&tmp, text)?;
    fs::rename(&tmp, file)
}

/// Err = the JS would have thrown (callers of applyPendingFiles swallow it); Ok(false) = nothing written.
pub fn apply_file(root: &Path, name: &str, incoming: &Value, replace: bool) -> std::io::Result<bool> {
    if name == "desktop-layout.json" {
        let Some(cur) = incoming.get("current").filter(|c| is_obj(c)) else { return Ok(false) };
        let file = root.join(name);
        let mut current = match crate::user_json::read(&file) { Some(v) if truthy(&v) => v, _ => serde_json::json!({"version": 1, "named": []}) };
        // a non-object file keeps its bytes: the JS assigns a property that JSON.stringify never shows
        if let Value::Object(m) = &mut current { m.insert("current".into(), cur.clone()); }
        write_replace(&file, &jsjson::stringify(&current))?;
        return Ok(true);
    }
    if !files().contains(&name) || !is_obj(incoming) { return Ok(false); }
    let mut clean = sanitize(incoming, "");
    if let Value::Object(m) = &mut clean { for k in drop_keys(name) { m.shift_remove(*k); } }
    let cget = |k: &str| clean.get(k).cloned();
    if name == "record-folder.json" && !folder_ok(cget("folder").as_ref()) { return Ok(false); }
    if name == "data-folders.json" && !folder_ok(cget("exportFolder").as_ref()) { return Ok(false); }
    let file = root.join(name);
    let current = crate::user_json::read(&file).filter(truthy).unwrap_or_else(|| Value::Object(Map::new()));
    let mut next = merge_into(&current, &clean, replace);
    // an import never turns live orders / AI trading on: they keep this PC's value
    let key = match name { "settings.json" => Some("liveOrdersEnabled"), "ai-settings.json" => Some("aiTradingEnabled"), "discord-settings.json" => Some("enabled"), _ => None };
    if let (Some(k), Value::Object(m)) = (key, &mut next) {
        m.insert(k.into(), Value::Bool(current.get(k) == Some(&Value::Bool(true))));
    }
    write_replace(&file, &jsjson::stringify_pretty(&next))?;
    Ok(true)
}

/// Called at the very start of the app, before any module reads its settings file. Never fails.
pub fn apply_pending_files(root: &Path) {
    let file = root.join(PENDING);
    let Some(mut pending) = read_json(&file) else { return };
    let Some(files) = pending.get("files").and_then(|f| f.as_object()).cloned() else { return };
    let replace = pending.get("mode").and_then(|m| m.as_str()) == Some("replace");
    for (name, value) in files.iter() { let _ = apply_file(root, name, value, replace); }
    if let Value::Object(m) = &mut pending { m.insert("files".into(), Value::Object(Map::new())); }
    let _ = fs::write(&file, jsjson::stringify(&pending));
}

pub struct Staged { pub text: String, pub files: usize, pub storage: usize }

/// The text of bundle-pending.json that bundle:stage writes (createdAt is passed in so tests can fix it).
pub fn stage_text(storage: &Value, files: &Value, mode_replace: bool, created_at: &str) -> Option<Staged> {
    let (Value::Object(st), Value::Object(fl)) = (storage, files) else { return None };
    let all = self::files();
    let keep: Map<String, Value> = fl.iter().filter(|(n, v)| (all.contains(&n.as_str()) || *n == "desktop-layout.json") && is_obj(v)).map(|(n, v)| (n.clone(), v.clone())).collect();
    let store: Map<String, Value> = st.iter().filter(|(_, v)| v.is_string()).map(|(k, v)| (k.clone(), v.clone())).collect();
    let n_files = keep.len();
    let mut doc = Map::new();
    doc.insert("createdAt".into(), Value::String(created_at.into()));
    doc.insert("mode".into(), Value::String(if mode_replace { "replace" } else { "merge" }.into()));
    doc.insert("files".into(), Value::Object(keep));
    doc.insert("storage".into(), Value::Object(store));
    Some(Staged { text: jsjson::stringify(&Value::Object(doc)), files: n_files, storage: st.len() })
}

/// bundle:pending-storage: the file is removed once read; returns the storage object when it has entries.
pub fn take_pending_storage(root: &Path) -> Option<Value> {
    let file = root.join(PENDING);
    let p = read_json(&file).filter(truthy)?;
    let _ = fs::remove_file(&file);
    p.get("storage").filter(|s| s.as_object().map(|m| !m.is_empty()).unwrap_or(false)).cloned()
}

pub fn stringify(v: &Value) -> String { jsjson::stringify(v) }
pub fn parse(text: &str) -> Option<Value> { jsjson::parse(text) }
