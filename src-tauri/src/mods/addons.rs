//! Add-ons: one `<id>.penny-addon.json` file that carries indicators (JavaScript / Pine source) and panels (HTML pages).
//! Files live in `<userData>/addons/installed`, on / off and the checked indicator descriptions in `<userData>/addons/state.json`,
//! what a panel saved in `<userData>/addons/data/<id>.json`. Channels `addons:list|inspect|install|enable|remove|storage`.
//!
//! Safety model (docs/ADDONS.md):
//! - indicator code runs only in renderer/script-runner.html (sandboxed frame + Worker, no network, 6 s limit);
//! - a panel page is served from `penny-addon://<id>/<panel>` with the CSP below into `<iframe sandbox="allow-scripts">`. Every
//!   add-on has its own site (`http://penny-addon.<id>.localhost`), so a page that hangs does not share a process with the
//!   app, the script runner or another add-on;
//! - a page reaches the app only through postMessage; renderer/module-host.mjs checks each call against the permissions
//!   listed here. There is no permission for orders, accounts, keys, files or the network: such a call does not exist.
use super::ext_common::{atomic, envelope, stringify};
use super::main_locale::{l, t};
use super::modules::{self, Dirs};
use crate::ipc::{unwrap, Ctx, Router};
use crate::jsutil::len16;
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

pub const FORMAT: &str = "penny-addon/1";
pub const SCHEME: &str = "penny-addon";
pub const PERMISSIONS: [&str; 5] = ["chart.read", "quotes.read", "candles.read", "symbols.open", "storage"];
const MAX_FILE: usize = 2 * 1024 * 1024;
const MAX_HTML: usize = 512 * 1024;
const MAX_META: usize = 512 * 1024;
const MAX_ITEMS: usize = 10;
const MAX_ADDONS: usize = 100;
const SUFFIX: &str = ".penny-addon.json";
const CSP: &str = "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src data:; font-src data:; form-action 'none'; base-uri 'none'; webrtc 'block'";
/// state.json and the data files are read, changed and written back: one at a time.
static LOCK: Mutex<()> = Mutex::new(());

const BASE_CSS: &str = r#"<style>:root{--bg:#141414;--fg:#d4d4d4;--dim:#9a9a9a;--line:#333;--card:#1c1c1c;--up:#26a69a;--down:#ef5350;color-scheme:dark}:root[data-theme=light]{--bg:#fdfaf3;--fg:#26231d;--dim:#6c6659;--line:#e0d6bf;--card:#f6f0e2;--up:#0b7d70;--down:#c62f2c;color-scheme:light}html,body{margin:0;background:var(--bg);color:var(--fg);font:13px/1.5 "Segoe UI","Malgun Gothic",system-ui,sans-serif}body{padding:10px}a,button,input,select{font:inherit;color:inherit}button,input,select{background:var(--card);border:1px solid var(--line);border-radius:6px;padding:4px 10px}</style>"#;
const SDK: &str = r#"(function(){var n=0,p={},on={chart:[],theme:[]},q=new URLSearchParams(location.search),root=document.documentElement;
function theme(v){root.dataset.theme=v==='light'?'light':'dark';}theme(q.get('theme'));root.lang=q.get('lang')==='en'?'en':'ko';
addEventListener('message',function(e){var d=e.data;if(e.source!==parent||!d||d.penny!==1)return;
if(d.ping){parent.postMessage({penny:1,pong:d.ping},'*');return;}
if(d.event){if(d.event==='theme')theme(d.data);(on[d.event]||[]).forEach(function(f){try{f(d.data);}catch(x){setTimeout(function(){throw x;});}});return;}
if(!p[d.id])return;var h=p[d.id];delete p[d.id];if(d.ok)h[0](d.data);else h[1](new Error(d.error||'failed'));});
function call(m,a){return new Promise(function(ok,no){var id=++n;p[id]=[ok,no];parent.postMessage({penny:1,id:id,method:m,args:a||{}},'*');});}
function fail(m){parent.postMessage({penny:1,fault:String(m||'error').slice(0,200)},'*');}
addEventListener('error',function(e){fail(e.message);});addEventListener('unhandledrejection',function(e){fail(e.reason&&e.reason.message||e.reason);});
window.penny={lang:root.lang,get theme(){return root.dataset.theme;},
chart:function(){return call('chart');},onChart:function(f){on.chart.push(f);return call('chart').then(f);},onTheme:function(f){on.theme.push(f);},
quotes:function(s){return call('quotes',{symbols:s});},candles:function(s,i,c){return call('candles',{symbol:s,interval:i,count:c});},openChart:function(s){return call('openChart',{symbol:s});},
storage:{get:function(k){return call('storage.get',{key:k});},set:function(k,v){return call('storage.set',{key:k,value:v});}},toast:function(t){return call('toast',{text:t});}};})();"#;

fn re(pattern: &str, cell: &'static OnceLock<regex::Regex>) -> &'static regex::Regex {
    cell.get_or_init(|| regex::Regex::new(pattern).unwrap())
}
/// Lower case words joined by single hyphens: also used in a host name and in the sub tab id `custom-adn-<addon>--<panel>`.
pub fn id_ok(s: &str, max: usize) -> bool {
    static R: OnceLock<regex::Regex> = OnceLock::new();
    s.len() >= 2 && s.len() <= max && re(r"^[a-z0-9]+(-[a-z0-9]+)*$", &R).is_match(s)
}
fn version(s: &str) -> Option<[u32; 3]> {
    let v: Vec<u32> = s.split('.').map(|p| (!p.is_empty() && p.len() <= 5 && p.bytes().all(|b| b.is_ascii_digit())).then(|| p.parse().ok()).flatten()).collect::<Option<_>>()?;
    v.try_into().ok()
}
/// None = fits this app, otherwise the reason.
fn incompatible(m: &Value, app: &str) -> Option<String> {
    let app_v = version(app).unwrap_or([0; 3]);
    let edge = |k: &str| m.get(k).and_then(Value::as_str).and_then(version);
    if edge("minApp").is_some_and(|v| app_v < v) {
        return Some(t("addons.err.minApp", &[("version", m["minApp"].as_str().unwrap_or("").into()), ("app", app.into())]));
    }
    if edge("maxApp").is_some_and(|v| app_v > v) {
        return Some(t("addons.err.maxApp", &[("version", m["maxApp"].as_str().unwrap_or("").into()), ("app", app.into())]));
    }
    None
}

/// Every problem of the file, as `{path, message}`; empty = valid.
pub fn validate(o: &Value) -> Vec<Value> {
    let mut errors: Vec<Value> = Vec::new();
    let mut add = |p: String, m: &str| errors.push(json!({"path": p, "message": l(m)}));
    let Some(root) = o.as_object() else {
        add("$".into(), "addons.err.json");
        return errors;
    };
    let text = |v: Option<&Value>, max: usize| v.and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty() && len16(s) <= max && !s.chars().any(|c| (c as u32) < 0x20));
    for k in root.keys().filter(|k| !["format", "manifest", "indicators", "panels"].contains(&k.as_str())) {
        add(format!("$.{k}"), "addons.err.unknown");
    }
    if root.get("format").and_then(Value::as_str) != Some(FORMAT) {
        add("$.format".into(), "addons.err.format");
    }
    match root.get("manifest").and_then(Value::as_object) {
        None => add("$.manifest".into(), "addons.err.manifest"),
        Some(m) => {
            for k in m.keys().filter(|k| !["id", "name", "version", "author", "description", "minApp", "maxApp", "permissions"].contains(&k.as_str())) {
                add(format!("$.manifest.{k}"), "addons.err.unknown");
            }
            if !m.get("id").and_then(Value::as_str).is_some_and(|s| id_ok(s, 32)) {
                add("$.manifest.id".into(), "addons.err.id");
            }
            if !text(m.get("name"), 40) {
                add("$.manifest.name".into(), "addons.err.name");
            }
            if !m.get("version").and_then(Value::as_str).is_some_and(|s| version(s).is_some()) {
                add("$.manifest.version".into(), "addons.err.version");
            }
            for k in ["minApp", "maxApp"] {
                if m.get(k).is_some_and(|v| v.as_str().and_then(version).is_none()) {
                    add(format!("$.manifest.{k}"), "addons.err.version");
                }
            }
            if m.get("author").is_some_and(|v| !v.as_str().is_some_and(|s| len16(s) <= 60)) {
                add("$.manifest.author".into(), "addons.err.text");
            }
            if m.get("description").is_some_and(|v| !v.as_str().is_some_and(|s| len16(s) <= 300)) {
                add("$.manifest.description".into(), "addons.err.text");
            }
            if m.get("permissions").is_some_and(|v| !v.as_array().is_some_and(|a| a.iter().all(|p| p.as_str().is_some_and(|s| PERMISSIONS.contains(&s))))) {
                add("$.manifest.permissions".into(), "addons.err.permission");
            }
        }
    }
    let mut total = 0;
    for kind in ["indicators", "panels"] {
        let Some(v) = root.get(kind) else { continue };
        let Some(list) = v.as_array().filter(|a| a.len() <= MAX_ITEMS) else {
            add(format!("$.{kind}"), "addons.err.list");
            continue;
        };
        total += list.len();
        let mut seen = std::collections::HashSet::new();
        for (i, it) in list.iter().enumerate() {
            let at = |k: &str| format!("$.{kind}[{i}].{k}");
            let Some(m) = it.as_object() else {
                add(format!("$.{kind}[{i}]"), "addons.err.list");
                continue;
            };
            let known: &[&str] = if kind == "panels" { &["id", "title", "html"] } else { &["id", "name", "lang", "code"] };
            for k in m.keys().filter(|k| !known.contains(&k.as_str())) {
                add(at(k), "addons.err.unknown");
            }
            if !m.get("id").and_then(Value::as_str).is_some_and(|s| id_ok(s, 16) && seen.insert(s.to_string())) {
                add(at("id"), "addons.err.itemId");
            }
            if kind == "panels" {
                if !text(m.get("title"), 20) {
                    add(at("title"), "addons.err.title");
                }
                if !m.get("html").and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty() && s.len() <= MAX_HTML) {
                    add(at("html"), "addons.err.html");
                }
            } else {
                if !text(m.get("name"), 30) {
                    add(at("name"), "addons.err.title");
                }
                let limit = match m.get("lang").and_then(Value::as_str) {
                    Some("js") => 20_000,
                    Some("pine") => 200_000,
                    _ => {
                        add(at("lang"), "addons.err.lang");
                        200_000
                    }
                };
                if !m.get("code").and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty() && len16(s) <= limit) {
                    add(at("code"), "addons.err.code");
                }
            }
        }
    }
    if total == 0 {
        add("$".into(), "addons.err.empty");
    }
    errors
}

pub struct Store {
    dir: PathBuf,
    app: String,
}

impl Store {
    pub fn new(user_data: &Path, app: &str) -> Store {
        Store { dir: user_data.join("addons"), app: app.to_string() }
    }
    fn file(&self, id: &str) -> PathBuf {
        self.dir.join("installed").join(format!("{id}{SUFFIX}"))
    }
    fn data_dirs(&self) -> Dirs {
        Dirs { inbox: self.dir.join("installed"), installed: self.dir.join("installed"), data: self.dir.join("data") }
    }
    fn state(&self) -> Map<String, Value> {
        std::fs::read(self.dir.join("state.json")).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()).and_then(|v| v["items"].as_object().cloned()).unwrap_or_default()
    }
    fn save_state(&self, items: Map<String, Value>) -> Result<(), String> {
        std::fs::create_dir_all(&self.dir).map_err(|e| e.to_string())?;
        atomic(&self.dir.join("state.json"), &stringify(&json!({"version": 1, "items": items}), 2))
    }
    /// The file of an installed add-on: the parsed object, or the errors that keep it from loading.
    fn read(&self, id: &str) -> Result<Value, Vec<Value>> {
        let one = |m: String| vec![json!({"path": "$", "message": m})];
        let f = self.file(id);
        let size = std::fs::metadata(&f).map_err(|e| one(e.to_string()))?.len();
        if size as usize > MAX_FILE {
            return Err(one(l("addons.err.size")));
        }
        let o = parse(&String::from_utf8_lossy(&std::fs::read(&f).map_err(|e| one(e.to_string()))?))?;
        let errors = validate(&o);
        if !errors.is_empty() {
            return Err(errors);
        }
        if o["manifest"]["id"] != json!(id) {
            return Err(one(l("addons.err.id")));
        }
        Ok(o)
    }

    /// A broken file is one row with `errors`; it never stops the others.
    fn ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = std::fs::read_dir(self.dir.join("installed"))
            .into_iter()
            .flatten()
            .filter_map(|e| e.ok()?.file_name().to_str()?.strip_suffix(SUFFIX).map(str::to_string))
            .filter(|id| id_ok(id, 32))
            .collect();
        ids.sort();
        ids
    }

    /// Every installed file is a row: one that is not shown could not be turned off or removed.
    pub fn list(&self) -> Value {
        let state = self.state();
        let rows = self.ids().into_iter().map(|id| {
            let st = state.get(&id);
            let enabled = st.is_some_and(|s| s["enabled"] == json!(true));
            match self.read(&id) {
                Err(errors) => json!({"id": id, "ok": false, "enabled": false, "errors": errors}),
                Ok(o) => {
                    let blocked = incompatible(&o["manifest"], &self.app);
                    let mut s = summary(&o);
                    s["ok"] = json!(true);
                    s["enabled"] = json!(enabled);
                    s["blocked"] = json!(blocked);
                    if let Some(list) = s["indicators"].as_array_mut() {
                        for i in list {
                            let meta = st.and_then(|x| x["meta"].get(i["id"].as_str().unwrap_or(""))).cloned();
                            i["meta"] = meta.unwrap_or(Value::Null);
                        }
                    }
                    s
                }
            }
        });
        json!({"items": rows.collect::<Vec<_>>(), "app": self.app})
    }

    /// Checks a file's text without storing it.
    pub fn inspect(&self, text: &str) -> Value {
        let o = match check_text(text) {
            Ok(o) => o,
            Err(errors) => return json!({"valid": false, "errors": errors}),
        };
        if let Some(m) = incompatible(&o["manifest"], &self.app) {
            return json!({"valid": false, "errors": [{"path": "$.manifest", "message": m}]});
        }
        let installed = self.read(o["manifest"]["id"].as_str().unwrap_or("")).ok().map(|x| x["manifest"]["version"].clone());
        json!({"valid": true, "addon": summary(&o), "installed": installed})
    }

    pub fn install(&self, text: &str, meta: &Value) -> Result<Value, String> {
        let r = self.inspect(text);
        if r["valid"] != json!(true) {
            return Err(r["errors"][0]["message"].as_str().unwrap_or("").to_string());
        }
        let o = check_text(text).map_err(|_| l("addons.err.json"))?;
        let id = o["manifest"]["id"].as_str().unwrap_or("").to_string();
        let meta = clean_meta(&o, meta)?;
        let _g = LOCK.lock().unwrap();
        let ids = self.ids();
        if ids.len() >= MAX_ADDONS && !ids.contains(&id) {
            return Err(l("addons.err.max"));
        }
        for d in ["installed", "data"] {
            std::fs::create_dir_all(self.dir.join(d)).map_err(|e| e.to_string())?;
        }
        atomic(&self.file(&id), &stringify(&o, 2))?;
        let mut st = self.state();
        st.insert(id.clone(), json!({"enabled": true, "meta": meta}));
        self.save_state(st)?;
        Ok(json!({"installed": id}))
    }

    pub fn enable(&self, id: &str, on: bool, meta: &Value) -> Result<Value, String> {
        if !id_ok(id, 32) {
            return Err(l("addons.err.id"));
        }
        let _g = LOCK.lock().unwrap();
        let mut st = self.state();
        if on {
            let o = self.read(id).map_err(|e| e[0]["message"].as_str().unwrap_or("").to_string())?;
            if let Some(m) = incompatible(&o["manifest"], &self.app) {
                return Err(m);
            }
            st.insert(id.to_string(), json!({"enabled": true, "meta": clean_meta(&o, meta)?}));
        } else if let Some(s) = st.get_mut(id) {
            s["enabled"] = json!(false);
        }
        self.save_state(st)?;
        Ok(json!({"id": id, "enabled": on}))
    }

    /// Removes the file, its state and what its panels saved.
    pub fn remove(&self, id: &str) -> Result<Value, String> {
        if !id_ok(id, 32) {
            return Err(l("addons.err.id"));
        }
        let _g = LOCK.lock().unwrap();
        for f in [self.file(id), self.dir.join("data").join(format!("{id}.json"))] {
            match std::fs::remove_file(&f) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.to_string()),
                _ => {}
            }
        }
        let mut st = self.state();
        st.shift_remove(id);
        self.save_state(st)?;
        Ok(json!({"removed": id}))
    }

    pub fn storage(&self, p: &Value) -> Result<Value, String> {
        let id = p["id"].as_str().unwrap_or("");
        if !id_ok(id, 32) || !self.file(id).is_file() {
            return Err(l("addons.err.id"));
        }
        let _g = LOCK.lock().unwrap();
        std::fs::create_dir_all(self.dir.join("data")).map_err(|e| e.to_string())?;
        modules::storage(&self.data_dirs(), p)
    }

    /// The page of one panel of an add-on that is on.
    fn page(&self, id: &str, panel: &str) -> Option<String> {
        if !id_ok(id, 32) || self.state().get(id)?["enabled"] != json!(true) {
            return None;
        }
        let o = self.read(id).ok()?;
        if incompatible(&o["manifest"], &self.app).is_some() {
            return None;
        }
        o["panels"].as_array()?.iter().find(|p| p["id"] == json!(panel))?["html"].as_str().map(page_html)
    }
}

fn parse(text: &str) -> Result<Value, Vec<Value>> {
    serde_json::from_str(text.trim_start_matches('\u{feff}')).map_err(|e| vec![json!({"path": "$", "message": format!("{} ({e})", l("addons.err.json"))})])
}
fn check_text(text: &str) -> Result<Value, Vec<Value>> {
    if text.len() > MAX_FILE {
        return Err(vec![json!({"path": "$", "message": l("addons.err.size")})]);
    }
    let o = parse(text)?;
    let errors = validate(&o);
    if errors.is_empty() {
        Ok(o)
    } else {
        Err(errors)
    }
}
/// What the page needs: the manifest, the indicators with their code, the panels without their html.
fn summary(o: &Value) -> Value {
    let mut s = o["manifest"].clone();
    let mut perms: Vec<Value> = Vec::new();
    for p in o["manifest"]["permissions"].as_array().into_iter().flatten() {
        if !perms.contains(p) {
            perms.push(p.clone());
        }
    }
    s["permissions"] = Value::Array(perms);
    s["indicators"] = o.get("indicators").cloned().unwrap_or(json!([]));
    s["panels"] = o["panels"].as_array().into_iter().flatten().map(|p| json!({"id": p["id"], "title": p["title"]})).collect();
    s
}
/// Indicator descriptions made by the page's test run, kept only for the indicators of this add-on.
fn clean_meta(o: &Value, meta: &Value) -> Result<Value, String> {
    let mut out = Map::new();
    for i in o["indicators"].as_array().into_iter().flatten() {
        let id = i["id"].as_str().unwrap_or("");
        let m = meta.get(id).filter(|m| m["plots"].as_array().is_some_and(|p| !p.is_empty()) && m["inputs"].is_array());
        out.insert(id.to_string(), m.cloned().ok_or_else(|| l("addons.err.check"))?);
    }
    let v = Value::Object(out);
    if v.to_string().len() > MAX_META {
        return Err(l("addons.err.size"));
    }
    Ok(v)
}
fn page_html(html: &str) -> String {
    static HEAD: OnceLock<regex::Regex> = OnceLock::new();
    let head = format!(r#"<meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">{BASE_CSS}<script>{SDK}</script>"#);
    match re(r"(?i)<head(\s[^>]*)?>", &HEAD).find(html) {
        Some(m) => format!("{}{}{}", &html[..m.end()], head, &html[m.end()..]),
        None => format!("<!doctype html><html><head>{head}</head><body>{html}</body></html>"),
    }
}

/// `penny-addon://<id>.localhost/<panel>` (WebView2: `http://penny-addon.<id>.localhost/<panel>`) -> (id, panel).
fn target(uri: &str) -> Option<(String, String)> {
    let u = url::Url::parse(uri).ok()?;
    let host = u.host_str()?.strip_suffix(".localhost")?;
    let id = host.strip_prefix("penny-addon.").unwrap_or(host).to_string();
    let panel = u.path().trim_matches('/').to_string();
    Some((id, panel))
}
pub fn scheme_answer(store: &Store, uri: &str) -> (u16, Vec<(&'static str, &'static str)>, Vec<u8>) {
    match target(uri).and_then(|(id, panel)| store.page(&id, &panel)) {
        Some(html) => (200, vec![("content-type", "text/html; charset=utf-8"), ("content-security-policy", CSP), ("cache-control", "no-store")], html.into_bytes()),
        None => (404, vec![("content-type", "text/plain; charset=utf-8"), ("content-security-policy", CSP), ("cache-control", "no-store")], b"add-on not found".to_vec()),
    }
}
pub fn handle_scheme(request: &tauri::http::Request<Vec<u8>>) -> tauri::http::Response<Vec<u8>> {
    let store = Store::new(&crate::ipc::user_data_dir(), env!("CARGO_PKG_VERSION"));
    let (status, headers, body) = scheme_answer(&store, &request.uri().to_string());
    let mut b = tauri::http::Response::builder().status(status);
    for (k, v) in headers {
        b = b.header(k, v);
    }
    b.body(body).unwrap_or_else(|_| tauri::http::Response::new(Vec::new()))
}

pub fn register(r: &mut Router, ctx: &Arc<Ctx>) {
    let store = Arc::new(Store::new(&ctx.user_data, &ctx.version));
    for ch in ["addons:list", "addons:inspect", "addons:install", "addons:enable", "addons:remove", "addons:storage"] {
        let store = store.clone();
        r.handle(ch, move |c| {
            let store = store.clone();
            async move {
                let p = unwrap(c.arg(0).clone());
                let s = |k: &str| p.get(k).and_then(Value::as_str).unwrap_or("").to_string();
                Ok(envelope(match ch {
                    "addons:list" => Ok(crate::ipc::wrap(store.list())),
                    "addons:inspect" => Ok(crate::ipc::wrap(store.inspect(&s("text")))),
                    "addons:install" => store.install(&s("text"), p.get("meta").unwrap_or(&Value::Null)),
                    "addons:enable" => store.enable(&s("id"), p.get("on") == Some(&Value::Bool(true)), p.get("meta").unwrap_or(&Value::Null)),
                    "addons:remove" => store.remove(&s("id")),
                    _ => store.storage(&p),
                }))
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(name: &str) -> Store {
        let d = std::env::temp_dir().join(format!("penny-addons-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        Store::new(&d, "4.1.0")
    }
    fn addon() -> Value {
        json!({"format": FORMAT, "manifest": {"id": "demo", "name": "Demo", "version": "1.0.0", "minApp": "4.1.0", "permissions": ["chart.read", "storage"]},
            "indicators": [{"id": "ema", "name": "EMA", "lang": "js", "code": "plot(close)"}], "panels": [{"id": "main", "title": "Main", "html": "<p>hi</p>"}]})
    }
    fn meta() -> Value {
        json!({"ema": {"plots": [{"title": "a"}], "inputs": []}, "other": {"plots": [1], "inputs": []}})
    }

    #[test]
    fn install_toggle_remove_and_reload() {
        let s = store("cycle");
        assert_eq!(s.list()["items"], json!([]));
        s.install(&addon().to_string(), &meta()).unwrap();
        // a new Store = the app after a restart
        let again = Store::new(s.dir.parent().unwrap(), "4.1.0");
        let row = again.list()["items"][0].clone();
        assert_eq!((&row["ok"], &row["enabled"], &row["blocked"]), (&json!(true), &json!(true), &Value::Null));
        assert_eq!(row["indicators"][0]["meta"]["plots"][0]["title"], "a");
        assert!(row["panels"][0].get("html").is_none());
        s.storage(&json!({"id": "demo", "op": "set", "key": "k", "value": 3})).unwrap();
        s.enable("demo", false, &Value::Null).unwrap();
        assert_eq!(again.list()["items"][0]["enabled"], json!(false));
        assert_eq!(scheme_answer(&again, "penny-addon://demo.localhost/main?theme=light").0, 404);
        s.enable("demo", true, &meta()).unwrap();
        assert_eq!(s.storage(&json!({"id": "demo", "op": "get", "key": "k"})).unwrap()["value"], json!(3));
        s.remove("demo").unwrap();
        assert_eq!(again.list()["items"], json!([]));
        assert!(!s.dir.join("data").join("demo.json").exists());
        let _ = std::fs::remove_dir_all(s.dir.parent().unwrap());
    }

    #[test]
    fn a_full_store_refuses_new_addons_and_hides_none() {
        let s = store("full");
        let named = |id: &str, version: &str| {
            let mut a = addon();
            a["manifest"]["id"] = json!(id);
            a["manifest"]["version"] = json!(version);
            a.to_string()
        };
        for i in 0..MAX_ADDONS {
            s.install(&named(&format!("a{i:03}"), "1.0.0"), &meta()).unwrap();
        }
        assert_eq!(s.install(&named("zz", "1.0.0"), &meta()).unwrap_err(), l("addons.err.max"));
        assert!(!s.file("zz").exists());
        s.install(&named("a000", "1.0.1"), &meta()).unwrap(); // an update is not a new one
        // more files than the limit (installed by an earlier version) are all listed
        std::fs::copy(s.file("a000"), s.file("zz")).unwrap();
        assert_eq!(s.list()["items"].as_array().unwrap().len(), MAX_ADDONS + 1);
        s.remove("zz").unwrap();
        s.remove("a001").unwrap();
        s.install(&named("yy", "1.0.0"), &meta()).unwrap();
        let _ = std::fs::remove_dir_all(s.dir.parent().unwrap());
    }

    #[test]
    fn page_is_served_with_a_closed_csp() {
        let s = store("page");
        s.install(&addon().to_string(), &meta()).unwrap();
        for uri in ["penny-addon://demo.localhost/main?theme=light", "http://penny-addon.demo.localhost/main"] {
            let (status, headers, body) = scheme_answer(&s, uri);
            assert_eq!(status, 200);
            assert!(headers.iter().any(|h| h.0 == "content-security-policy" && h.1.starts_with("default-src 'none'")));
            assert!(String::from_utf8(body).unwrap().contains("<p>hi</p>"));
        }
        for uri in ["penny-addon://demo.localhost/none", "penny-addon://nope.localhost/main", "penny-addon://localhost/main", "penny-addon://demo.localhost/../state.json"] {
            assert_eq!(scheme_answer(&s, uri).0, 404, "{uri}");
        }
        let _ = std::fs::remove_dir_all(s.dir.parent().unwrap());
    }

    #[test]
    fn broken_files_are_rows_not_failures() {
        let s = store("broken");
        s.install(&addon().to_string(), &meta()).unwrap();
        std::fs::write(s.file("bad"), "{ not json").unwrap();
        let mut wrong = addon();
        wrong["manifest"]["id"] = json!("else");
        std::fs::write(s.file("moved"), wrong.to_string()).unwrap();
        let mut newer = addon();
        newer["manifest"]["id"] = json!("newer");
        newer["manifest"]["minApp"] = json!("9.0.0");
        std::fs::write(s.file("newer"), newer.to_string()).unwrap();
        let rows = s.list()["items"].as_array().unwrap().clone();
        let of = |id: &str| rows.iter().find(|r| r["id"] == json!(id)).unwrap().clone();
        assert_eq!(of("demo")["ok"], json!(true));
        assert_eq!(of("bad")["ok"], json!(false));
        assert_eq!(of("moved")["ok"], json!(false));
        assert!(of("newer")["blocked"].is_string());
        assert!(s.enable("newer", true, &meta()).is_err());
        std::fs::write(s.dir.join("state.json"), "garbage").unwrap();
        assert_eq!(s.list()["items"].as_array().unwrap().iter().find(|r| r["id"] == json!("demo")).unwrap()["enabled"], json!(false));
        s.remove("bad").unwrap();
        let _ = std::fs::remove_dir_all(s.dir.parent().unwrap());
    }

    #[test]
    fn rejects_what_the_format_does_not_allow() {
        let bad = |f: &dyn Fn(&mut Value)| {
            let mut a = addon();
            f(&mut a);
            validate(&a).len()
        };
        assert_eq!(validate(&addon()).len(), 0);
        assert_eq!(bad(&|a| a["manifest"]["permissions"] = json!(["orders.write"])), 1);
        assert_eq!(bad(&|a| a["manifest"]["permissions"] = json!(["network"])), 1);
        for id in ["..", "a/b", "A", "a--b", "-ab", "ab-", "a.b", "x"] {
            assert_eq!(bad(&|a| a["manifest"]["id"] = json!(id)), 1, "{id}");
        }
        assert_eq!(bad(&|a| a["manifest"]["version"] = json!("1.0")), 1);
        assert_eq!(bad(&|a| a["indicators"][0]["lang"] = json!("python")), 1);
        assert_eq!(bad(&|a| a["extra"] = json!(1)), 1);
        assert_eq!(bad(&|a| { let p = a["panels"][0].clone(); a["panels"] = json!([p.clone(), p]) }), 1);
        assert_eq!(bad(&|a| { a["panels"] = json!([]); a["indicators"] = json!([]) }), 1);
        assert!(!validate(&json!([])).is_empty());
        let s = store("reject");
        assert!(s.install(&addon().to_string(), &json!({})).is_err()); // indicator never passed the test run
        assert!(!s.file("demo").exists());
        assert_eq!(s.inspect("nope")["valid"], json!(false));
    }
}
