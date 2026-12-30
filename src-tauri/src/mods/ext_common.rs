//! Shared helpers of the `ext` batch (extensions, extension-schema, extension-spec, modules, record-video, chart-capture):
//! JS value semantics (`in`, truthiness, Object.keys order, String()), JSON.stringify bytes (rust-core `prefs_jsjson`,
//! included by path), Node `path.join` / `path.resolve` / `path.isAbsolute` on Windows, the local-time file stamp,
//! the `Pictures` / `Videos` folders and the shell actions (open a folder, show a file in Explorer).
//! Not a JS module of its own (no `register`).
#![allow(dead_code)]
#[path = "../../../rust-core/src/prefs_jsjson.rs"]
pub mod jsjson;

use crate::ipc::Ctx;
use crate::jsutil::js_string;
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// JS truthiness of a present value (`None` = undefined = falsy).
pub fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

/// `String(v)` where `v` may be undefined (`None` -> "undefined").
pub fn js_str(v: Option<&Value>) -> String {
    match v {
        None => "undefined".into(),
        Some(v) => js_string(v),
    }
}

/// Property key of `v` (what `v in obj` / `obj[v]` use).
pub fn js_key(v: Option<&Value>) -> String {
    js_str(v)
}

/// Names every plain object answers `true` for with the `in` operator (Object.prototype).
pub const PROTO_KEYS: [&str; 12] = [
    "constructor", "__defineGetter__", "__defineSetter__", "hasOwnProperty", "__lookupGetter__", "__lookupSetter__",
    "isPrototypeOf", "propertyIsEnumerable", "toString", "valueOf", "__proto__", "toLocaleString",
];

/// `key in obj` for a constant object whose own keys are `own`.
pub fn js_in(key: Option<&Value>, own: &[&str]) -> bool {
    let k = js_key(key);
    own.contains(&k.as_str()) || PROTO_KEYS.contains(&k.as_str())
}

fn array_index(k: &str) -> Option<u32> {
    if k.is_empty() || k.len() > 10 || !k.bytes().all(|b| b.is_ascii_digit()) || (k.len() > 1 && k.starts_with('0')) {
        return None;
    }
    let n: u64 = k.parse().ok()?;
    (n < 4294967295).then_some(n as u32)
}

/// `Object.keys(o)` order: integer-like keys ascending first, then the rest in insertion order.
pub fn js_keys(o: &Map<String, Value>) -> Vec<String> {
    let mut idx: Vec<(u32, String)> = Vec::new();
    let mut rest = Vec::new();
    for k in o.keys() {
        match array_index(k) {
            Some(i) => idx.push((i, k.clone())),
            None => rest.push(k.clone()),
        }
    }
    idx.sort_by_key(|t| t.0);
    idx.into_iter().map(|t| t.1).chain(rest).collect()
}

/// `Object.keys(v)` for any value that `typeof v === 'object'` accepts (arrays give their indices).
pub fn keys_of(v: &Value) -> Vec<String> {
    match v {
        Value::Object(o) => js_keys(o),
        Value::Array(a) => (0..a.len()).map(|i| i.to_string()).collect(),
        _ => vec![],
    }
}

/// `v && typeof v === 'object' && !Array.isArray(v)`
pub fn is_obj(v: Option<&Value>) -> bool {
    matches!(v, Some(Value::Object(_)))
}

/// `Number.isInteger(v)`
pub fn is_int(v: Option<&Value>) -> Option<f64> {
    let f = v?.as_f64()?;
    (f.is_finite() && f.fract() == 0.0).then_some(f)
}

/// JSON.stringify(v, null, indent) bytes as V8 writes them.
pub fn stringify(v: &Value, indent: usize) -> String {
    jsjson::stringify(v, indent)
}

/// JSON.parse of a file read as utf8 (invalid bytes become U+FFFD like Node's decoder).
pub fn parse_file(file: &Path) -> Result<Value, String> {
    let b = std::fs::read(file).map_err(|e| e.to_string())?;
    let s = String::from_utf8_lossy(&b);
    serde_json::from_str(&s).map_err(|e| e.to_string())
}

/// `fs.writeFileSync(f+'.tmp', text); fs.renameSync(f+'.tmp', f)`
pub fn atomic(file: &Path, text: &str) -> Result<(), String> {
    let mut tmp = file.as_os_str().to_owned();
    tmp.push(".tmp");
    std::fs::write(&tmp, text).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, file).map_err(|e| e.to_string())
}

/// `s.trim()` with the JS whitespace set.
pub fn trim(s: &str) -> &str {
    jsjson::trim(s)
}

// ---- Node path (win32) ----

/// `path.isAbsolute` (win32): leading slash/backslash, or a drive letter followed by a slash.
pub fn node_is_absolute(p: &str) -> bool {
    let b = p.as_bytes();
    if b.first().is_some_and(|c| *c == b'/' || *c == b'\\') {
        return true;
    }
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'/' || b[2] == b'\\')
}

/// `path.normalize` (win32) for the shapes this batch meets: `C:\...`, `\\server\share\...`, relative paths.
pub fn node_normalize(p: &str) -> String {
    if p.is_empty() {
        return ".".into();
    }
    let s = p.replace('/', "\\");
    let (prefix, rest, absolute) = if s.len() >= 2 && s.as_bytes()[1] == b':' && s.as_bytes()[0].is_ascii_alphabetic() {
        let r = &s[2..];
        (s[..2].to_string(), r.to_string(), r.starts_with('\\'))
    } else if let Some(r) = s.strip_prefix("\\\\") {
        // UNC: \\server\share
        let mut it = r.splitn(3, '\\');
        let server = it.next().unwrap_or("");
        let share = it.next().unwrap_or("");
        let tail = it.next().unwrap_or("");
        (format!("\\\\{server}\\{share}"), format!("\\{tail}"), true)
    } else {
        (String::new(), s.clone(), s.starts_with('\\'))
    };
    let mut out: Vec<&str> = Vec::new();
    for seg in rest.split('\\') {
        match seg {
            "" | "." => {}
            ".." => {
                if out.last().is_some_and(|l| *l != "..") {
                    out.pop();
                } else if !absolute {
                    out.push("..");
                }
            }
            x => out.push(x),
        }
    }
    let mut body = out.join("\\");
    let trailing = rest.ends_with('\\') && !body.is_empty();
    if trailing {
        body.push('\\');
    }
    if absolute {
        format!("{prefix}\\{body}")
    } else if body.is_empty() {
        if prefix.is_empty() { ".".into() } else { prefix }
    } else {
        format!("{prefix}{body}")
    }
}

/// `path.join(a, b, ...)` (win32).
pub fn node_join(parts: &[&str]) -> String {
    let joined: Vec<&str> = parts.iter().copied().filter(|p| !p.is_empty()).collect();
    if joined.is_empty() {
        return ".".into();
    }
    node_normalize(&joined.join("\\"))
}

/// `path.resolve(p)` (relative to the process folder, like Node).
pub fn node_resolve(p: &str) -> String {
    let cwd = std::env::current_dir().map(|d| d.to_string_lossy().into_owned()).unwrap_or_default();
    let full = if node_is_absolute(p) && !(p.starts_with('/') || p.starts_with('\\')) || p.starts_with("\\\\") || p.starts_with("//") {
        p.to_string()
    } else if p.starts_with('/') || p.starts_with('\\') {
        format!("{}{}", &cwd[..2.min(cwd.len())], p)
    } else {
        format!("{cwd}\\{p}")
    };
    let n = node_normalize(&full);
    // resolve drops a trailing separator (except on a bare root)
    if n.ends_with('\\') && n.len() > 3 { n[..n.len() - 1].to_string() } else { n }
}

/// `path.dirname` (win32), enough for absolute paths produced by `node_resolve`.
pub fn node_dirname(p: &str) -> String {
    match p.rfind('\\') {
        Some(i) if i > 2 => p[..i].to_string(),
        Some(i) => p[..=i].to_string(),
        None => ".".into(),
    }
}

// ---- time ----

/// `YYYYMMDD-HHMMSS` of the local clock (the JS `stamp()` of record-video / chart-capture).
pub fn stamp() -> String {
    #[cfg(windows)]
    {
        let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
        format!("{:04}{:02}{:02}-{:02}{:02}{:02}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond)
    }
    #[cfg(not(windows))]
    {
        let s = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        format!("{s}")
    }
}

/// `String(s || 'chart').replace(/[^A-Za-z0-9_.-]+/g, '-').replace(/^-+|-+$/g, '').slice(0, 40) || 'chart'`
pub fn safe_file_name(s: Option<&Value>) -> String {
    let base = if truthy(s) { js_str(s) } else { "chart".into() };
    let mut out = String::new();
    let mut run = false;
    for c in base.chars() {
        if c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '-' {
            out.push(c);
            run = false;
        } else if !run {
            out.push('-');
            run = true;
        }
    }
    let t = out.trim_matches('-');
    let t: String = t.chars().take(40).collect();
    if t.is_empty() { "chart".into() } else { t }
}

// ---- known folders and shell ----

/// `app.getPath('videos' | 'pictures')`. In the headless harness `PENNY_PATH_VIDEOS` / `PENNY_PATH_PICTURES` stand in.
pub fn known_dir(ctx: &Ctx, which: &str) -> PathBuf {
    let env = if which == "videos" { "PENNY_PATH_VIDEOS" } else { "PENNY_PATH_PICTURES" };
    if let Some(p) = std::env::var_os(env).filter(|s| !s.is_empty()) {
        return PathBuf::from(p);
    }
    if let Some(app) = &ctx.app {
        use tauri::Manager as _;
        let r = if which == "videos" { app.path().video_dir() } else { app.path().picture_dir() };
        if let Ok(p) = r {
            return p;
        }
    }
    let home = std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_default();
    home.join(if which == "videos" { "Videos" } else { "Pictures" })
}

/// data-folders.cjs `reachable`: an existing folder, or a path that can be created (no dangling link or missing drive on the way).
fn reachable(p: &std::path::Path) -> bool {
    for a in p.ancestors().filter(|a| !a.as_os_str().is_empty()) {
        if let Ok(m) = std::fs::metadata(a) {
            return m.is_dir();
        }
        if std::fs::symlink_metadata(a).is_ok() {
            return false;
        }
    }
    false
}
/// data-folders.cjs `mediaFolder`: Videos/Pictures, or Documents / the home folder when nothing can be created there (a link whose
/// target was moved: "os error 183").
pub fn media_dir(ctx: &Ctx, which: &str) -> PathBuf {
    let first = known_dir(ctx, which);
    if reachable(&first) {
        return first;
    }
    let home = std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_default();
    [PathBuf::from(super::prefs_common::documents(ctx)), home].into_iter().find(|p| reachable(p)).unwrap_or(first)
}

/// `await shell.openPath(p)`: "" on success, otherwise the error text. No-op in the harness (no app).
pub fn open_path(ctx: &Ctx, p: &str) -> String {
    if ctx.app.is_none() {
        return String::new();
    }
    match tauri_plugin_opener::open_path(p, None::<&str>) {
        Ok(()) => String::new(),
        Err(e) => e.to_string(),
    }
}

/// `shell.showItemInFolder(p)`. No-op in the harness.
pub fn show_item_in_folder(ctx: &Ctx, p: &str) {
    if ctx.app.is_some() {
        let _ = tauri_plugin_opener::reveal_item_in_dir(p);
    }
}

/// `p.x` where `p` may be null: Node's TypeError text for reading a property of null.
pub fn null_read(prop: &str) -> String {
    format!("Cannot read properties of null (reading '{prop}')")
}

static KO: OnceLock<Map<String, Value>> = OnceLock::new();
/// Korean UI string (renderer/locales/ko.mjs). Used where the JS runs renderer code in Node, where `localStorage`
/// is missing and `renderer/i18n.mjs` always picks Korean (formula.mjs validation messages).
pub fn ko(key: &str) -> String {
    let t = KO.get_or_init(|| {
        let text = std::fs::read_to_string(crate::host::app_root().join("renderer").join("locales").join("ko.mjs")).unwrap_or_default();
        match (text.find('{'), text.rfind('}')) {
            (Some(a), Some(b)) if b > a => serde_json::from_str(&text[a..=b]).unwrap_or_default(),
            _ => Map::new(),
        }
    });
    t.get(key).and_then(|v| v.as_str()).map(String::from).unwrap_or_else(|| format!("Unknown UI translation key: {key}"))
}

/// shelf-catalog.json `icons` (read once from the app folder).
pub fn catalog_icons() -> &'static Vec<String> {
    static ICONS: OnceLock<Vec<String>> = OnceLock::new();
    ICONS.get_or_init(|| {
        let v = parse_file(&crate::host::app_root().join("shelf-catalog.json")).unwrap_or(Value::Null);
        v.get("icons").and_then(|a| a.as_array()).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default()
    })
}

/// Ok/err envelope of the `wrap` helper most of these modules use.
pub fn envelope(r: Result<Value, String>) -> Value {
    match r {
        Ok(data) => serde_json::json!({"ok": true, "data": data}),
        Err(message) => serde_json::json!({"ok": false, "error": {"message": message}}),
    }
}
