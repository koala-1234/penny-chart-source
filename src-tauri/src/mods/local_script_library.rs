//! Port of `local-script-library.cjs`: user-installed Pine files (`indicators:local-list|code|import|delete`).
//! Same folders (`<exe dir>/indicators`, `<userData>/local-indicators`) and the same `library.json` bytes.
//! Differences from the JS: fs/JSON error messages are Rust's; a `null` argument acts like `{}`.
use super::main_locale::l;
use super::sidecar_state;
use crate::ipc::{Ctx, Router};
use crate::jsutil::{js_string, slice16, len16};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

type R<T> = Result<T, String>;

#[derive(Clone)]
pub struct Library {
    root: PathBuf,
    sources: Map<String, Value>,
    items: Vec<Value>,
}

fn valid_id(id: &str) -> bool {
    (1..=120).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}
fn valid_id_v(v: &Value) -> bool {
    v.as_str().is_some_and(valid_id)
}
fn code_file(root: &Path, id: &str) -> PathBuf {
    root.join("code").join(format!("{id}.pine"))
}
fn falsy(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::Bool(b) => !b,
        Value::Number(n) => n.as_f64() == Some(0.0),
        Value::String(s) => s.is_empty(),
        _ => false,
    }
}
fn or<'a>(v: Option<&'a Value>, d: &'a Value) -> &'a Value {
    match v {
        Some(x) if !falsy(x) => x,
        _ => d,
    }
}

pub fn read_library(root: &Path) -> R<Library> {
    let manifest = root.join("library.json");
    if !manifest.exists() {
        return Ok(Library { root: root.into(), sources: Map::new(), items: vec![] });
    }
    if std::fs::metadata(&manifest).map_err(|e| e.to_string())?.len() > 4 * 1024 * 1024 {
        return Err(l("ui.4371fccd213b"));
    }
    let text = std::fs::read_to_string(&manifest).map_err(|e| e.to_string())?;
    let m: Value = penny_core::user_json::parse(&text).map_err(|e| e.to_string())?;
    let Some(list) = m.get("items").and_then(|x| x.as_array()).filter(|a| a.len() <= 10000) else {
        return Err(l("ui.ad15907f4449"));
    };
    let mut seen = std::collections::HashSet::new();
    let mut items = Vec::new();
    let empty = json!("");
    let local = json!("local");
    for item in list {
        let Some(id) = item.get("id").and_then(|x| x.as_str()).filter(|id| valid_id(id)) else { continue };
        let Some(name) = item.get("name").and_then(|x| x.as_str()) else { continue };
        if seen.contains(id) || !code_file(root, id).exists() {
            continue;
        }
        seen.insert(id.to_string());
        items.push(json!({
            "id": id,
            "name": slice16(name, 200),
            "group": slice16(&js_string(or(item.get("group"), &empty)), 100),
            "source": slice16(&js_string(or(item.get("source"), &local)), 80),
        }));
    }
    let mut sources = Map::new();
    for item in &items {
        let src = item["source"].as_str().unwrap_or("").to_string();
        let title = or(m.get("sources").and_then(|s| s.get(&src)).and_then(|s| s.get("title")), &item["source"]).clone();
        sources.insert(src, json!({"title": slice16(&js_string(&title), 160)}));
    }
    Ok(Library { root: root.into(), sources, items })
}

pub fn read_code(lib: &Library, id: &Value) -> R<String> {
    let ok = id.as_str().filter(|s| valid_id(s) && lib.items.iter().any(|i| i["id"] == **s));
    let Some(id) = ok else { return Err(l("ui.93518f48d1cf")) };
    let file = code_file(&lib.root, id);
    if std::fs::metadata(&file).map_err(|e| e.to_string())?.len() > 1024 * 1024 {
        return Err(l("ui.518876484266"));
    }
    let s = std::fs::read(&file).map_err(|e| e.to_string())?;
    let s = String::from_utf8_lossy(&s).into_owned();
    Ok(s.strip_prefix('\u{feff}').map(String::from).unwrap_or(s))
}

fn write_manifest(root: &Path, lib: &Library) -> R<()> {
    let file = root.join("library.json");
    let temp = root.join("library.json.tmp");
    let text = serde_json::to_string_pretty(&json!({"sources": lib.sources, "items": lib.items})).map_err(|e| e.to_string())?;
    std::fs::write(&temp, text).map_err(|e| e.to_string())?;
    std::fs::rename(&temp, &file).map_err(|e| e.to_string())
}

pub struct Places {
    pub installed: PathBuf,
    pub retained: PathBuf,
}

impl Places {
    pub fn new(ctx: &Ctx) -> Places {
        let exe_dir = crate::ipc::exe_dir();
        Places { installed: exe_dir.join("indicators"), retained: ctx.user_data.join("local-indicators") }
    }
}

fn mtime(m: &std::fs::Metadata) -> f64 {
    m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs_f64() * 1000.0).unwrap_or(0.0)
}

pub fn locate(p: &Places) -> R<Library> {
    if !p.installed.join("library.json").exists() {
        return read_library(&p.retained);
    }
    let mut library = read_library(&p.installed)?;
    let merged = (|| -> R<Library> {
        let old = read_library(&p.retained)?;
        std::fs::create_dir_all(p.retained.join("code")).map_err(|e| e.to_string())?;
        for item in &library.items {
            let id = item["id"].as_str().unwrap_or("");
            let (from, to) = (code_file(&p.installed, id), code_file(&p.retained, id));
            let src = std::fs::metadata(&from).map_err(|e| e.to_string())?;
            let copy = match std::fs::metadata(&to) {
                Ok(dst) => src.len() != dst.len() || mtime(&src) > mtime(&dst),
                Err(_) => true,
            };
            if copy {
                std::fs::copy(&from, &to).map_err(|e| e.to_string())?;
            }
        }
        let extra: Vec<Value> = old.items.iter().filter(|i| !library.items.iter().any(|j| j["id"] == i["id"])).cloned().collect();
        for item in extra {
            library.items.push(item.clone());
            if item["source"] != "user" {
                continue;
            }
            let id = item["id"].as_str().unwrap_or("");
            let _ = std::fs::create_dir_all(p.installed.join("code")).and_then(|_| std::fs::copy(code_file(&p.retained, id), code_file(&p.installed, id)));
        }
        let mut sources = old.sources.clone();
        for (k, v) in &library.sources {
            sources.insert(k.clone(), v.clone());
        }
        library.sources = sources;
        write_manifest(&p.retained, &library)?;
        let _ = write_manifest(&p.installed, &library);
        read_library(&p.retained)
    })();
    Ok(merged.unwrap_or(library))
}

fn sha256_hex(s: &str) -> String {
    use sha2::Digest as _;
    sha2::Sha256::digest(s.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

fn pine_like(code: &str) -> bool {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"//@version\s*=|(?-u:\b)(?:indicator|study|strategy)\s*\(").unwrap()).is_match(code)
}

pub fn import_pine(p: &Places, a: &Value) -> R<Value> {
    let code = a.get("code").and_then(|c| c.as_str()).filter(|c| !c.trim().is_empty() && len16(c) <= 200000 && pine_like(c));
    let Some(code) = code else { return Err(l("ui.7262647cb441")) };
    let id = format!("user-{}", sha256_hex(code));
    let default_name = json!(l("ui.5f46bb977069"));
    let name = js_string(or(a.get("name"), &default_name));
    static EXT: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let name = EXT.get_or_init(|| regex::Regex::new(r"(?i)\.(pine|txt)$").unwrap()).replace(&name, "").into_owned();
    let item = json!({"id": id, "name": slice16(&name, 200), "group": "", "source": "user"});
    let _ = locate(p)?;
    let mut location: Option<String> = None;
    for root in [&p.retained, &p.installed] {
        let r = (|| -> R<String> {
            let mut lib = read_library(root)?;
            std::fs::create_dir_all(root.join("code")).map_err(|e| e.to_string())?;
            let file = code_file(root, &id);
            std::fs::write(&file, code).map_err(|e| e.to_string())?;
            lib.items.retain(|i| i["id"] != json!(id));
            lib.items.push(item.clone());
            lib.sources.insert("user".into(), json!({"title": l("ui.5f46bb977069")}));
            write_manifest(root, &lib)?;
            Ok(file.to_string_lossy().into_owned())
        })();
        match r {
            Ok(file) => {
                if root == &p.installed || location.is_none() {
                    location = Some(file);
                }
            }
            Err(e) if root == &p.retained => return Err(e),
            Err(_) => {}
        }
    }
    Ok(json!({"item": item, "location": location.map(Value::String).unwrap_or(Value::Null)}))
}

pub fn delete_pine(p: &Places, a: &Value) -> R<Value> {
    let id = a.get("id").filter(|v| !v.is_null());
    if id.is_some_and(|v| !valid_id_v(v)) {
        return Err(l("ui.4df6bb8e1457"));
    }
    let code = a.get("code").filter(|v| !v.is_null());
    if code.is_some_and(|c| c.as_str().is_none_or(|s| len16(s) > 200000)) {
        return Err(l("ui.f9684877f3ab"));
    }
    let roots = [&p.installed, &p.retained];
    let mut ids: Vec<String> = id.and_then(|v| v.as_str()).map(|s| vec![s.to_string()]).unwrap_or_default();
    let code_hash = code.and_then(|c| c.as_str()).filter(|s| !s.is_empty()).map(sha256_hex);
    if let (Some(h), true) = (&code_hash, ids.is_empty()) {
        for root in roots {
            let lib = read_library(root)?;
            for item in &lib.items {
                if &sha256_hex(&read_code(&lib, &item["id"])?) == h {
                    let s = item["id"].as_str().unwrap_or("").to_string();
                    if !ids.contains(&s) {
                        ids.push(s);
                    }
                }
            }
        }
    }
    for root in roots {
        let mut lib = read_library(root)?;
        let has = |i: &Value| i["id"].as_str().is_some_and(|s| ids.iter().any(|x| x == s));
        let removed: Vec<Value> = lib.items.iter().filter(|i| has(i)).cloned().collect();
        if removed.is_empty() {
            continue;
        }
        lib.items.retain(|i| !has(i));
        write_manifest(root, &lib)?;
        for item in removed {
            let _ = std::fs::remove_file(code_file(root, item["id"].as_str().unwrap_or("")));
        }
    }
    Ok(json!({"ids": ids}))
}

fn list(lib: &Library) -> Value {
    json!({"sources": lib.sources, "items": lib.items})
}

pub fn register(r: &mut Router, ctx: &Arc<Ctx>) {
    let cache: Arc<Mutex<Option<Library>>> = Arc::new(Mutex::new(None));
    let places = Arc::new(Places::new(ctx));
    for ch in ["indicators:local-list", "indicators:local-code", "indicators:local-import", "indicators:local-delete"] {
        let (cache, places) = (cache.clone(), places.clone());
        r.handle(ch, move |c| {
            let (cache, places) = (cache.clone(), places.clone());
            async move {
                let arg = crate::ipc::unwrap(c.arg(0).clone());
                let res: R<Value> = if sidecar_state::security_locked(&c.ctx).await {
                    Err(l("ui.e42ef4bafaf6"))
                } else {
                    let load = || -> R<Library> {
                        let mut g = cache.lock().unwrap();
                        if g.is_none() {
                            *g = Some(locate(&places)?);
                        }
                        Ok(g.clone().unwrap())
                    };
                    let reload = || {
                        if let Ok(lib) = locate(&places) {
                            *cache.lock().unwrap() = Some(lib);
                        } else {
                            *cache.lock().unwrap() = None;
                        }
                    };
                    match ch {
                        "indicators:local-list" => load().map(|l| list(&l)),
                        "indicators:local-code" => load().and_then(|l| read_code(&l, &arg)).map(|code| json!({"code": code})),
                        "indicators:local-import" => {
                            let r = import_pine(&places, if arg.is_object() { &arg } else { &Value::Null });
                            if r.is_ok() {
                                reload();
                            }
                            r
                        }
                        _ => {
                            let r = delete_pine(&places, if arg.is_object() { &arg } else { &Value::Null });
                            if r.is_ok() {
                                reload();
                            }
                            r
                        }
                    }
                };
                Ok(match res {
                    Ok(data) => json!({"ok": true, "data": crate::ipc::wrap(data)}),
                    Err(message) => json!({"ok": false, "error": {"message": message}}),
                })
            }
        });
    }
}
