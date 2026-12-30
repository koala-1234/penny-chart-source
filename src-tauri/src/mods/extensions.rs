//! Port of `extensions.cjs`: the declarative extension store (`extensions:list|spec|propose|install|remove|discard|open-folder`)
//! in `<userData>/extensions/{inbox,installed}`. Same files and bytes (JSON.stringify(obj,null,2) via `ext_common::stringify`).
//! Differences: the text after the "cannot read" prefix of a broken file is serde's JSON error, not V8's (tests normalise
//! it); OS error texts are Rust's; JSON with lone surrogates or numbers beyond f64 cannot be read (JS reads them).
use super::ext_common::{atomic, envelope, js_str, node_join, open_path, parse_file, stringify, truthy};
use super::extension_schema::validate_extension;
use super::extension_spec::spec_text;
use super::main_locale::l;
use crate::ipc::{undef, unwrap, wrap, Ctx, Router};
use crate::jsutil::{len16, slice16};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const MAX_BYTES: u64 = 256 * 1024;
const PATH_ARRAY: &str = "The \"path\" argument must be of type string. Received an instance of Array";

pub fn safe_name(n: &str) -> bool {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,100}\.penny\.json$").unwrap()).is_match(n)
}

pub struct Store {
    pub inbox: PathBuf,
    pub installed: PathBuf,
    pub inbox_str: String,
}

impl Store {
    pub fn new(user_data: &Path) -> Store {
        let ud = user_data.to_string_lossy();
        let inbox_str = node_join(&[&ud, "extensions", "inbox"]);
        let installed = PathBuf::from(node_join(&[&ud, "extensions", "installed"]));
        Store { inbox: PathBuf::from(&inbox_str), installed, inbox_str }
    }
}

fn read_err(name: &Value, msg: &str) -> Value {
    json!({"name": wrap(name.clone()), "ok": false, "errors": [{"path": "$", "message": msg}], "summary": {"adds": []}})
}

/// `read(dir, name)`: one *.penny.json validated (codec-ready result).
pub fn read(dir: &Path, name: &Value) -> Value {
    let Some(n) = name.as_str() else {
        return read_err(name, &(l("ui.8ad53d173bb0") + &slice16(PATH_ARRAY, 120)));
    };
    let file = dir.join(n);
    let st = match std::fs::metadata(&file) {
        Ok(s) => s,
        // Node's text for the usual case, so the message the user sees stays the same
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let m = format!("ENOENT: no such file or directory, stat '{}'", file.to_string_lossy());
            return read_err(name, &(l("ui.8ad53d173bb0") + &slice16(&m, 120)));
        }
        Err(e) => return read_err(name, &(l("ui.8ad53d173bb0") + &slice16(&e.to_string(), 120))),
    };
    if !st.is_file() || st.len() > MAX_BYTES {
        return read_err(name, &l("ui.6b97cb92d36a"));
    }
    let obj = match parse_file(&file) {
        Ok(v) => v,
        Err(e) => return read_err(name, &(l("ui.8ad53d173bb0") + &slice16(&e, 120))),
    };
    match validate_extension(Some(&obj)) {
        Ok(v) => {
            let ok = v["ok"] == json!(true);
            let mut out = serde_json::Map::new();
            out.insert("name".into(), json!(n));
            for (k, x) in v.as_object().unwrap() {
                out.insert(k.clone(), x.clone());
            }
            out.insert("extension".into(), if ok { wrap(obj) } else { undef() });
            Value::Object(out)
        }
        Err(e) => read_err(name, &(l("ui.8ad53d173bb0") + &slice16(&e, 120))),
    }
}

fn names(dir: &Path) -> Result<Vec<String>, String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .map_err(|e| e.to_string())?
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| safe_name(n))
        .collect();
    v.sort();
    v.truncate(100);
    Ok(v)
}

pub fn list(s: &Store) -> Result<Value, String> {
    let inbox: Vec<Value> = names(&s.inbox)?.into_iter().map(|n| read(&s.inbox, &json!(n))).collect();
    let installed: Vec<Value> = names(&s.installed)?.into_iter().map(|n| read(&s.installed, &json!(n))).collect();
    Ok(json!({"inbox": inbox, "installed": installed, "inboxPath": s.inbox_str}))
}

fn field<'a>(p: &'a Value, k: &str) -> Option<&'a Value> {
    p.as_object().and_then(|o| o.get(k))
}
fn raw(v: Option<&Value>) -> Value {
    v.cloned().map(wrap).unwrap_or_else(undef)
}

pub fn propose(s: &Store, p: &Value) -> Result<Value, String> {
    let mut obj = field(p, "extension").cloned();
    if let Some(Value::String(t)) = &obj {
        match serde_json::from_str::<Value>(t) {
            Ok(v) => obj = Some(v),
            Err(_) => return Ok(json!({"valid": false, "errors": [{"path": "$", "message": l("ui.f5de10475397")}]})),
        }
    }
    let v = validate_extension(obj.as_ref())?;
    if v["ok"] != json!(true) {
        return Ok(json!({"valid": false, "errors": v["errors"]}));
    }
    let obj = obj.unwrap();
    let text = stringify(&obj, 2);
    if len16(&text) as u64 > MAX_BYTES {
        return Err(l("ui.6b97cb92d36a"));
    }
    let name = format!("{}.penny.json", js_str(obj["manifest"].get("id")));
    if !safe_name(&name) {
        return Err(l("ui.e7f91e876e11"));
    }
    atomic(&s.inbox.join(&name), &text)?;
    Ok(json!({"valid": true, "name": name, "summary": v["summary"]}))
}

pub fn install(s: &Store, p: &Value) -> Result<Value, String> {
    let name = field(p, "name").cloned().unwrap_or(Value::Null);
    let shown = if field(p, "name").is_some() { js_str(Some(&name)) } else { "undefined".into() };
    if !safe_name(&shown) {
        return Err(l("ui.61849abdafcd"));
    }
    let r = read(&s.inbox, &name);
    if r["ok"] != json!(true) {
        let e0 = &r["errors"][0];
        return Err(format!("{}{} {}", l("ui.2cd62d7b32e9"), e0["path"].as_str().unwrap_or(""), e0["message"].as_str().unwrap_or("")));
    }
    let id = r["summary"]["id"].as_str().unwrap_or("").to_string();
    let ext = unwrap(r["extension"].clone());
    atomic(&s.installed.join(format!("{id}.penny.json")), &stringify(&ext, 2))?;
    std::fs::remove_file(s.inbox.join(name.as_str().unwrap_or(""))).map_err(|e| e.to_string())?;
    Ok(json!({"installed": id}))
}

pub fn remove(s: &Store, p: &Value) -> Result<Value, String> {
    let name = format!("{}.penny.json", js_str(field(p, "id")));
    if !safe_name(&name) {
        return Err(l("ui.47341f0df63e"));
    }
    let f = s.installed.join(&name);
    if !f.exists() {
        return Err(l("ui.c417c714d50c"));
    }
    std::fs::remove_file(&f).map_err(|e| e.to_string())?;
    Ok(json!({"removed": raw(field(p, "id"))}))
}

pub fn discard(s: &Store, p: &Value) -> Result<Value, String> {
    let name = field(p, "name");
    if !safe_name(&js_str(name)) {
        return Err(l("ui.61849abdafcd"));
    }
    let Some(n) = name.and_then(|v| v.as_str()) else { return Err(PATH_ARRAY.into()) };
    let f = s.inbox.join(n);
    if f.exists() {
        std::fs::remove_file(&f).map_err(|e| e.to_string())?;
    }
    Ok(json!({"discarded": n}))
}

pub fn register(r: &mut Router, ctx: &Arc<Ctx>) {
    let store = Arc::new(Store::new(&ctx.user_data));
    for d in [&store.inbox, &store.installed] {
        let _ = std::fs::create_dir_all(d);
    }
    for ch in ["extensions:list", "extensions:spec", "extensions:propose", "extensions:install", "extensions:remove", "extensions:discard", "extensions:open-folder"] {
        let store = store.clone();
        r.handle(ch, move |c| {
            let store = store.clone();
            async move {
                let a = unwrap(c.arg(0).clone());
                // fn(p||{})
                let p = if truthy(Some(&a)) { a } else { json!({}) };
                let res = match ch {
                    "extensions:list" => list(&store),
                    "extensions:spec" => Ok(json!({"text": spec_text()})),
                    "extensions:propose" => propose(&store, &p),
                    "extensions:install" => install(&store, &p),
                    "extensions:remove" => remove(&store, &p),
                    "extensions:discard" => discard(&store, &p),
                    _ => {
                        let err = open_path(&c.ctx, &store.inbox_str);
                        if err.is_empty() { Ok(json!({"opened": store.inbox_str})) } else { Err(err) }
                    }
                };
                Ok(envelope(res))
            }
        });
    }
}
