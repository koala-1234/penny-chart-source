//! Port of `modules.cjs`: shelf modules (one JSON file carrying a small web page) in `<userData>/modules/{inbox,installed,data}`,
//! channels `modules:list|spec|propose|install|discard|remove|storage`, and the `penny-module://` page scheme
//! (`handle_scheme`, to be registered by main.rs with `register_asynchronous_uri_scheme_protocol("penny-module", ...)`).
//! Same files and bytes (JSON.stringify via `ext_common::stringify`).
//! Differences:
//! - the permission labels / call texts inside `modules:spec` follow the current language on every call (the JS fixes
//!   them when the module is loaded, so it only changes after a restart);
//! - `modules:storage` with a key named like an Object.prototype member (`__proto__`, `constructor`) reads null here
//!   (JS returns the prototype member); a data file that holds a non-object is treated as `{}`;
//! - on WebView2 a custom scheme is reached as `http://penny-module.localhost/<host>/...` (wry), so `handle_scheme` takes
//!   the module host from the first path segment when the URL host is `localhost` / `*.localhost`, and from the URL
//!   host otherwise (`penny-module://<id>/`). The renderer still builds `penny-module://<id>/` (see the report).
use super::ext_common::{atomic, envelope, js_keys, js_str, keys_of, node_join, stringify, trim, truthy};
use super::main_locale::{l, t};
use crate::ipc::{undef, unwrap, wrap, Ctx, Router};
use crate::jsutil::len16;
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const FORMAT: &str = "penny-module/1";
pub const SCHEME: &str = "penny-module";
const MAX_HTML: usize = 512 * 1024;
const RUNNER_HOST: &str = "script-runner";
const PERM_KEYS: [&str; 4] = ["quotes.read", "candles.read", "symbols.open", "storage"];
const CSP: &str = "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src data:; font-src data:";
const RUNNER_CSP: &str = "default-src 'none'; script-src 'unsafe-inline' 'unsafe-eval' blob:; worker-src blob:";
const BASE_CSS: &str = r#"<style>html,body{margin:0;background:#141414;color:#d4d4d4;font:13px/1.5 "Segoe UI","Malgun Gothic",system-ui,sans-serif}body{padding:10px}a,button{font:inherit}</style>"#;
const SDK: &str = r#"(function(){var n=0,p={};addEventListener('message',function(e){var d=e.data;if(!d||d.penny!==1||!p[d.id])return;var h=p[d.id];delete p[d.id];if(d.ok)h[0](d.data);else h[1](new Error(d.error||'failed'));});
function call(m,a){return new Promise(function(ok,no){var id=++n;p[id]=[ok,no];parent.postMessage({penny:1,id:id,method:m,args:a||{}},'*');});}
window.penny={quotes:function(s){return call('quotes',{symbols:s});},candles:function(s,i,c){return call('candles',{symbol:s,interval:i,count:c});},openChart:function(s){return call('openChart',{symbol:s});},
storage:{get:function(k){return call('storage.get',{key:k});},set:function(k,v){return call('storage.set',{key:k,value:v});}},toast:function(t){return call('toast',{text:t});}};})();"#;

fn permissions() -> Vec<(&'static str, String)> {
    vec![
        ("quotes.read", l("ui.8a9ee9f70630")),
        ("candles.read", l("ui.efeba92e473f")),
        ("symbols.open", l("ui.f32e46ac039b")),
        ("storage", l("ui.1927603988aa")),
    ]
}
fn calls() -> Vec<(&'static str, String)> {
    vec![
        ("penny.quotes(symbols)", "quotes.read  -> [{symbol,name,price,previousClose,changePercent,time}]".into()),
        ("penny.candles(symbol, interval, count)", l("ui.703b0a258620")),
        ("penny.openChart(symbol)", l("ui.cea358311808")),
        ("penny.storage.get(key) / penny.storage.set(key, value)", l("ui.9900e19089ac")),
        ("penny.toast(text)", l("ui.45d8a3a9e2c7")),
    ]
}

pub fn id_ok(s: &str) -> bool {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"^[a-z0-9][a-z0-9-]{1,48}$").unwrap()).is_match(s)
}

/// `validateModule(obj)`: `{ok:false, errors}` or `{ok:true, errors:[], summary}` (summary is codec-ready).
pub fn validate_module(obj: Option<&Value>) -> Value {
    let mut errors: Vec<Value> = Vec::new();
    let mut add = |p: String, m: String| errors.push(json!({"path": p, "message": m}));
    let Some(o) = obj.and_then(|v| v.as_object()) else {
        return json!({"ok": false, "errors": [{"path": "$", "message": l("ui.0e7243fbc51c")}]});
    };
    for k in js_keys(o) {
        if !["format", "manifest", "html"].contains(&k.as_str()) {
            add(format!("$.{k}"), l("ui.47839fceeab1"));
        }
    }
    if o.get("format").and_then(|f| f.as_str()) != Some(FORMAT) {
        add("$.format".into(), format!("\"{FORMAT}{}", l("ui.335c0454fc98")));
    }
    let m = o.get("manifest").filter(|m| m.is_object() || m.is_array());
    match m {
        None => add("$.manifest".into(), l("ui.df7d7b172a2d")),
        Some(m) => {
            for k in keys_of(m) {
                if !["id", "name", "version", "description", "author", "permissions"].contains(&k.as_str()) {
                    add(format!("$.manifest.{k}"), l("ui.47839fceeab1"));
                }
            }
            let g = |k: &str| m.as_object().and_then(|o| o.get(k));
            match g("id").and_then(|v| v.as_str()) {
                Some(id) if id_ok(id) => {
                    if id == RUNNER_HOST {
                        add("$.manifest.id".into(), l("ui.e384d62c215c"));
                    }
                }
                _ => add("$.manifest.id".into(), l("ui.2927c4f3d275")),
            }
            if !g("name").and_then(|v| v.as_str()).is_some_and(|s| !trim(s).is_empty() && len16(s) <= 20) {
                add("$.manifest.name".into(), l("ui.30ee36997e57"));
            }
            static VER: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
            let vre = VER.get_or_init(|| regex::Regex::new(r"^[0-9]+[.][0-9]+[.][0-9]+$").unwrap());
            if !g("version").and_then(|v| v.as_str()).is_some_and(|s| vre.is_match(s)) {
                add("$.manifest.version".into(), l("ui.efa431c78fe0"));
            }
            if g("description").is_some_and(|d| !d.as_str().is_some_and(|s| len16(s) <= 300)) {
                add("$.manifest.description".into(), l("ui.e8e866c00dc8"));
            }
            if g("author").is_some_and(|d| !d.as_str().is_some_and(|s| len16(s) <= 60)) {
                add("$.manifest.author".into(), l("ui.95b4492fef7b"));
            }
            let perms_ok = g("permissions").and_then(|p| p.as_array()).is_some_and(|a| a.len() <= 8 && a.iter().all(|p| PERM_KEYS.contains(&js_str(Some(p)).as_str())));
            if !perms_ok {
                add("$.manifest.permissions".into(), l("ui.5221f2e049b3") + &PERM_KEYS.join(", "));
            }
        }
    }
    match o.get("html").and_then(|h| h.as_str()) {
        Some(h) if !trim(h).is_empty() => {
            if h.len() > MAX_HTML {
                add("$.html".into(), l("ui.9c31bf31a848"));
            } else {
                static EXT: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
                static NET: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
                let ext = EXT.get_or_init(|| regex::Regex::new(r#"(?i)<(script|link|img|iframe|source|video|audio)[^>]+(src|href)\s*=\s*["']?\s*(https?:|//|file:|ftp:)"#).unwrap());
                let net = NET.get_or_init(|| regex::Regex::new(r"(?-u:\b)(fetch|XMLHttpRequest|WebSocket|EventSource|importScripts)(?-u:\b)").unwrap());
                if ext.is_match(h) {
                    add("$.html".into(), l("ui.f613a8df1feb"));
                }
                if net.is_match(h) {
                    add("$.html".into(), l("ui.d711524bd5c9"));
                }
            }
        }
        _ => add("$.html".into(), l("ui.3d75df1e4b2c")),
    }
    if !errors.is_empty() {
        return json!({"ok": false, "errors": errors});
    }
    let m = &o["manifest"];
    let desc = if truthy(m.get("description")) { m["description"].clone() } else { json!("") };
    let summary = json!({"id": m["id"], "name": m["name"], "version": m["version"], "description": desc,
        "permissions": m["permissions"], "bytes": o["html"].as_str().unwrap().len()});
    json!({"ok": true, "errors": [], "summary": wrap(summary)})
}

/// The served page: the module html with the bridge SDK and base style injected into its head.
pub fn page(html: &str) -> String {
    let head = format!(r#"<meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">{BASE_CSS}<script>{SDK}</script>"#);
    static HEAD: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = HEAD.get_or_init(|| regex::Regex::new(r"(?i)<head[^>]*>").unwrap());
    match re.find(html) {
        Some(m) => format!("{}{}{}", &html[..m.end()], head, &html[m.end()..]),
        None => format!("<!doctype html><html><head>{head}</head><body>{html}</body></html>"),
    }
}

pub fn spec_text() -> String {
    let perms = permissions().iter().map(|(k, v)| format!("  - {k}: {v}")).collect::<Vec<_>>().join("\n");
    let calls = calls().iter().map(|(k, v)| format!("  - {k}  {v}")).collect::<Vec<_>>().join("\n");
    t("ui.7fedcacdd996", &[("p0", FORMAT.into()), ("p1", FORMAT.into()), ("p2", perms), ("p3", calls), ("p4", FORMAT.into())])
}

pub struct Dirs {
    pub inbox: PathBuf,
    pub installed: PathBuf,
    pub data: PathBuf,
}

impl Dirs {
    pub fn new(user_data: &Path) -> Dirs {
        let ud = user_data.to_string_lossy();
        let d = |n: &str| PathBuf::from(node_join(&[&ud, "modules", n]));
        Dirs { inbox: d("inbox"), installed: d("installed"), data: d("data") }
    }
}

fn file_of(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.penny-module.json"))
}

/// `readOne(dir, id)`: None = unreadable; Some(Ok((obj, summary))) or Some(Err(())) for an invalid file.
pub fn read_one(dir: &Path, id: &str) -> Option<Result<(Value, Value), ()>> {
    if !id_ok(id) {
        return None;
    }
    let f = file_of(dir, id);
    let st = std::fs::metadata(&f).ok()?;
    if !st.is_file() || st.len() as usize > MAX_HTML + 8192 {
        return None;
    }
    let obj = super::ext_common::parse_file(&f).ok()?;
    let v = validate_module(Some(&obj));
    Some(if v["ok"] == json!(true) { Ok((obj, v["summary"].clone())) } else { Err(()) })
}

fn names(dir: &Path) -> Result<Vec<String>, String> {
    const SUF: &str = ".penny-module.json";
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .map_err(|e| e.to_string())?
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(SUF))
        .map(|n| n[..n.len() - SUF.len()].to_string())
        .filter(|id| id_ok(id))
        .collect();
    v.sort();
    v.truncate(100);
    Ok(v)
}

pub fn list(d: &Dirs) -> Result<Value, String> {
    let pick = |dir: &Path| -> Result<Vec<Value>, String> {
        Ok(names(dir)?
            .into_iter()
            .map(|id| match read_one(dir, &id) {
                Some(Ok((_, s))) => s,
                _ => json!({"id": id, "error": true}),
            })
            .collect())
    };
    Ok(json!({"inbox": pick(&d.inbox)?, "installed": pick(&d.installed)?}))
}

fn field<'a>(p: &'a Value, k: &str) -> Option<&'a Value> {
    p.as_object().and_then(|o| o.get(k))
}
fn raw(v: Option<&Value>) -> Value {
    v.cloned().map(wrap).unwrap_or_else(undef)
}

pub fn propose(d: &Dirs, p: &Value) -> Result<Value, String> {
    let mut obj = field(p, "module").cloned();
    if let Some(Value::String(t)) = &obj {
        match serde_json::from_str::<Value>(t) {
            Ok(v) => obj = Some(v),
            Err(_) => return Ok(json!({"valid": false, "errors": [{"path": "$", "message": l("ui.b9375aa349dd")}]})),
        }
    }
    let v = validate_module(obj.as_ref());
    if v["ok"] != json!(true) {
        return Ok(json!({"valid": false, "errors": v["errors"]}));
    }
    let obj = obj.unwrap();
    atomic(&file_of(&d.inbox, obj["manifest"]["id"].as_str().unwrap_or("")), &stringify(&obj, 2))?;
    Ok(json!({"valid": true, "summary": v["summary"]}))
}

pub fn install(d: &Dirs, p: &Value) -> Result<Value, String> {
    let id = js_str(field(p, "id"));
    let Some(Ok((obj, summary))) = read_one(&d.inbox, &id) else { return Err(l("ui.0a50d305a5d5")) };
    let sid = summary["id"].as_str().unwrap_or("").to_string();
    atomic(&file_of(&d.installed, &sid), &stringify(&obj, 2))?;
    std::fs::remove_file(file_of(&d.inbox, &sid)).map_err(|e| e.to_string())?;
    Ok(json!({"installed": summary}))
}

fn rm_force(f: &Path) -> Result<(), String> {
    match std::fs::remove_file(f) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

pub fn discard(d: &Dirs, p: &Value) -> Result<Value, String> {
    let id = js_str(field(p, "id"));
    if id_ok(&id) {
        rm_force(&file_of(&d.inbox, &id))?;
    }
    Ok(json!({"discarded": raw(field(p, "id"))}))
}

pub fn remove(d: &Dirs, p: &Value) -> Result<Value, String> {
    let id = js_str(field(p, "id"));
    if !id_ok(&id) {
        return Err(l("ui.47341f0df63e"));
    }
    rm_force(&file_of(&d.installed, &id))?;
    rm_force(&d.data.join(format!("{id}.json")))?;
    Ok(json!({"removed": raw(field(p, "id"))}))
}

pub fn storage(d: &Dirs, p: &Value) -> Result<Value, String> {
    let id = js_str(field(p, "id"));
    let key = field(p, "key").and_then(|k| k.as_str()).filter(|k| !k.is_empty() && len16(k) <= 80);
    let Some(key) = key.filter(|_| id_ok(&id)) else { return Err(l("ui.6a8560f5b0d4")) };
    let file = d.data.join(format!("{id}.json"));
    let mut all: Map<String, Value> = super::ext_common::parse_file(&file).ok().and_then(|v| v.as_object().cloned()).unwrap_or_default();
    let op = field(p, "op");
    if op.and_then(|o| o.as_str()) == Some("get") {
        return Ok(json!({"value": all.get(key).cloned().map(wrap).unwrap_or(Value::Null)}));
    }
    if op.and_then(|o| o.as_str()) != Some("set") {
        return Err(l("ui.b7b66815429f"));
    }
    match field(p, "value") {
        None | Some(Value::Null) => {
            all.shift_remove(key);
        }
        Some(v) => {
            all.insert(key.to_string(), v.clone());
        }
    }
    let text = stringify(&Value::Object(all), 0);
    if text.len() > 64 * 1024 {
        return Err(l("ui.f11505b7aa65"));
    }
    atomic(&file, &text)?;
    Ok(json!({"saved": true}))
}

pub fn register(r: &mut Router, ctx: &Arc<Ctx>) {
    let dirs = Arc::new(Dirs::new(&ctx.user_data));
    for d in [&dirs.inbox, &dirs.installed, &dirs.data] {
        let _ = std::fs::create_dir_all(d);
    }
    // headless contract test only (no app = `--ipc-harness`): the page answer of a penny-module URL
    if ctx.app.is_none() {
        r.handle("__test:penny-module", |c| async move {
            let uri = c.arg(0).as_str().unwrap_or("").to_string();
            let (status, headers, body) = scheme_answer(&c.ctx.root, &c.ctx.user_data, &uri);
            let h = |k: &str| headers.iter().find(|x| x.0 == k).map(|x| json!(x.1)).unwrap_or(Value::Null);
            Ok(json!({"status": status, "type": h("content-type"), "csp": h("content-security-policy"), "body": String::from_utf8_lossy(&body)}))
        });
    }
    for ch in ["modules:list", "modules:spec", "modules:propose", "modules:install", "modules:discard", "modules:remove", "modules:storage"] {
        let dirs = dirs.clone();
        r.handle(ch, move |c| {
            let dirs = dirs.clone();
            async move {
                let a = unwrap(c.arg(0).clone());
                let p = if truthy(Some(&a)) { a } else { json!({}) };
                let res = match ch {
                    "modules:list" => list(&dirs),
                    "modules:spec" => Ok(json!({"text": spec_text()})),
                    "modules:propose" => propose(&dirs, &p),
                    "modules:install" => install(&dirs, &p),
                    "modules:discard" => discard(&dirs, &p),
                    "modules:remove" => remove(&dirs, &p),
                    _ => storage(&dirs, &p),
                };
                Ok(envelope(res))
            }
        });
    }
}

/// Module host of a scheme URL (see the file doc for the WebView2 form).
pub fn scheme_host(uri: &str) -> String {
    let Ok(u) = url::Url::parse(uri) else { return String::new() };
    let host = u.host_str().unwrap_or("").to_string();
    if host == "localhost" || host.ends_with(".localhost") {
        return u.path_segments().and_then(|mut s| s.next()).unwrap_or("").to_string();
    }
    host
}

/// Status, content type, CSP and body for a scheme request (pure; used by `handle_scheme` and the contract test).
pub fn scheme_answer(root: &Path, user_data: &Path, uri: &str) -> (u16, Vec<(&'static str, &'static str)>, Vec<u8>) {
    let host = scheme_host(uri);
    if host == RUNNER_HOST {
        let body = std::fs::read(root.join("renderer").join("script-runner.html")).unwrap_or_default();
        let body = String::from_utf8_lossy(&body).into_owned().into_bytes();
        return (200, vec![("content-type", "text/html; charset=utf-8"), ("content-security-policy", RUNNER_CSP), ("cache-control", "no-store")], body);
    }
    let dirs = Dirs::new(user_data);
    let (dir, id) = match host.strip_prefix("preview-") {
        Some(id) => (&dirs.inbox, id.to_string()),
        None => (&dirs.installed, host.clone()),
    };
    match read_one(dir, &id) {
        Some(Ok((obj, _))) => {
            let html = page(obj["html"].as_str().unwrap_or(""));
            (200, vec![("content-type", "text/html; charset=utf-8"), ("content-security-policy", CSP), ("cache-control", "no-store")], html.into_bytes())
        }
        _ => (404, vec![("content-type", "text/plain;charset=UTF-8")], b"module not found".to_vec()),
    }
}

/// `protocol.handle('penny-module', ...)` for Tauri: register in main.rs with
/// `.register_asynchronous_uri_scheme_protocol("penny-module", |ctx, req, responder| { let app = ctx.app_handle().clone();
///   tauri::async_runtime::spawn_blocking(move || responder.respond(mods::modules::handle_scheme(&app, &req))); })`.
pub fn handle_scheme(_app: &tauri::AppHandle, request: &tauri::http::Request<Vec<u8>>) -> tauri::http::Response<Vec<u8>> {
    let uri = request.uri().to_string();
    let (status, headers, body) = scheme_answer(&crate::host::app_root(), &crate::ipc::user_data_dir(), &uri);
    let mut b = tauri::http::Response::builder().status(status);
    for (k, v) in headers {
        b = b.header(k, v);
    }
    b.body(body).unwrap_or_else(|_| tauri::http::Response::new(Vec::new()))
}
