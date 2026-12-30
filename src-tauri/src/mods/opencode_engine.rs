//! Port of `opencode-engine.cjs`: find the OpenCode CLI, read its model catalog (`opencode models --verbose --pure`,
//! cached 5 min), check a model selection, and build the OpenCode config that points its MCP server `openalgo` at this app.
//! Difference: the MCP command is `[<penny-chart-rust.exe>, "--mcp-server"]` (JS: `[<electron exe>, <copied script>]` with
//! `ELECTRON_RUN_AS_NODE` in the environment). Catalog error texts are the same locale keys.
use super::ai_common::{env_dir, home, is_file, js_str, run, where_exe, EnvSpec};
use super::main_locale::t;
use serde_json::{json, Map, Value};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

pub const MUSE: &str = "opencode/muse-spark-1.3-contributor-free";

/// `parseModels(text)`
pub fn parse_models(text: &str) -> Vec<Value> {
    static ANSI: OnceLock<regex::Regex> = OnceLock::new();
    static ID: OnceLock<regex::Regex> = OnceLock::new();
    static VAR: OnceLock<regex::Regex> = OnceLock::new();
    let ansi = ANSI.get_or_init(|| regex::Regex::new(r"\x1b\[[0-9;]*m").unwrap());
    let id_re = ID.get_or_init(|| regex::Regex::new(r"^[a-zA-Z0-9._-]+/[a-zA-Z0-9._:/-]+$").unwrap());
    let var_re = VAR.get_or_init(|| regex::Regex::new(r"^[a-zA-Z0-9_-]{1,40}$").unwrap());
    let clean = ansi.replace_all(text, "");
    let mut models = vec![];
    let (mut id, mut buffer, mut depth, mut quoted, mut escaped): (Option<String>, String, i64, bool, bool) = (None, String::new(), 0, false, false);
    for line in clean.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        let trimmed = super::ui_common::js_trim(line);
        if depth == 0 && id_re.is_match(trimmed) {
            id = Some(trimmed.to_string());
            continue;
        }
        let Some(cur) = id.clone() else { continue };
        if depth == 0 && !trimmed.starts_with('{') {
            continue;
        }
        buffer.push_str(line);
        buffer.push('\n');
        for c in line.chars() {
            if escaped {
                escaped = false;
                continue;
            }
            if quoted && c == '\\' {
                escaped = true;
                continue;
            }
            if c == '"' {
                quoted = !quoted;
            }
            if !quoted {
                if c == '{' {
                    depth += 1;
                }
                if c == '}' {
                    depth -= 1;
                }
            }
        }
        if depth == 0 {
            if let Ok(m) = serde_json::from_str::<Value>(&buffer) {
                let cost_in = m.get("cost").and_then(|c| c.get("input"));
                let free = cost_in.and_then(|v| v.as_f64()).is_some_and(|f| f.is_finite())
                    && cost_in.and_then(|v| v.as_f64()) == Some(0.0)
                    && m.get("cost").and_then(|c| c.get("output")).and_then(|v| v.as_f64()) == Some(0.0);
                let name = m.get("name").filter(|v| super::ai_common::truthy(Some(v))).map(|v| js_str(Some(v))).unwrap_or_else(|| cur.clone());
                let provider = m
                    .get("providerID")
                    .filter(|v| super::ai_common::truthy(Some(v)))
                    .map(|v| js_str(Some(v)))
                    .unwrap_or_else(|| cur.split('/').next().unwrap_or("").to_string());
                let variants: Vec<Value> = match m.get("variants") {
                    Some(Value::Object(o)) => o.keys().filter(|k| var_re.is_match(k)).map(|k| json!(k)).collect(),
                    Some(Value::Array(a)) => (0..a.len()).map(|i| i.to_string()).filter(|k| var_re.is_match(k)).map(|k| json!(k)).collect(),
                    Some(Value::String(s)) if !s.is_empty() => (0..crate::jsutil::len16(s)).map(|i| i.to_string()).filter(|k| var_re.is_match(k)).map(|k| json!(k)).collect(),
                    _ => vec![],
                };
                models.push(json!({
                    "engine": "opencode", "id": cur, "name": name, "provider": provider, "free": free,
                    "costLabel": t(if free { "ai.costFree" } else { "ai.costCheck" }, &[]),
                    "variants": variants,
                    "tools": m.get("capabilities").and_then(|c| c.get("toolcall")) == Some(&json!(true)),
                    "available": m.get("status") != Some(&json!("deprecated")),
                }));
            }
            id = None;
            buffer.clear();
        }
    }
    models
}

/// `find()`: `where.exe opencode` (.exe only), then the npm and ~/.opencode installs.
pub async fn find() -> Option<String> {
    let mut list: Vec<String> = where_exe("opencode").await.into_iter().filter(|p| p.to_ascii_lowercase().ends_with(".exe")).collect();
    list.push(env_dir("APPDATA").join("npm").join("node_modules").join("opencode-ai").join("bin").join("opencode.exe").to_string_lossy().into());
    list.push(home().join(".opencode").join("bin").join("opencode.exe").to_string_lossy().into());
    list.into_iter().find(|p| is_file(&PathBuf::from(p)))
}

/// `config({command, script, environment})` with `command` = the full MCP command line.
pub fn config(command: &[String], environment: &Map<String, Value>) -> Value {
    json!({
        "$schema": "https://opencode.ai/config.json", "share": "disabled", "autoupdate": false, "plugin": [],
        "permission": {"*": "ask", "openalgo_*": "allow", "webfetch": "allow", "websearch": "allow"},
        "mcp": {"openalgo": {"type": "local", "command": command, "environment": environment, "enabled": true, "timeout": 15000}}
    })
}

/// `{exe, models, error}`
#[derive(Clone)]
pub struct Catalog {
    pub exe: Option<String>,
    pub models: Vec<Value>,
    pub error: Option<String>,
}

/// `createEngine()`
#[derive(Default)]
pub struct Engine {
    cached: Mutex<Option<(Instant, Catalog)>>,
    pending: tokio::sync::Mutex<()>,
}
impl Engine {
    pub async fn catalog(&self, refresh: bool) -> Catalog {
        let fresh = |g: &Option<(Instant, Catalog)>, since: Option<Instant>| {
            g.as_ref().filter(|(at, _)| at.elapsed() < Duration::from_secs(300) && since.is_none_or(|s| *at >= s)).map(|(_, c)| c.clone())
        };
        if !refresh {
            if let Some(c) = fresh(&self.cached.lock().unwrap(), None) {
                return c;
            }
        }
        // one listing at a time; a caller that waited gets the listing that finished meanwhile (`if(pending)return pending`)
        let asked = Instant::now();
        let _g = self.pending.lock().await;
        if let Some(c) = fresh(&self.cached.lock().unwrap(), Some(asked)) {
            return c;
        }
        let value = match find().await {
            None => Catalog { exe: None, models: vec![], error: Some(t("en103.main.opencode.missing", &[])) },
            Some(exe) => {
                let env = EnvSpec::default().with("OPENCODE_DISABLE_AUTOUPDATE", "true");
                let r = run(&exe, &["models", "--verbose", "--pure"], 20000, None, Some(&env)).await;
                let failed = r.code != 0;
                Catalog {
                    exe: Some(exe),
                    models: if failed { vec![] } else { parse_models(&r.out) },
                    error: failed.then(|| t("en103.main.opencode.listFail", &[])),
                }
            }
        };
        *self.cached.lock().unwrap() = Some((Instant::now(), value.clone()));
        value
    }
    /// `selection(settings)` -> (catalog, model)
    pub async fn selection(&self, settings: &Value) -> Result<(Catalog, Value), String> {
        let c = self.catalog(false).await;
        let m = c.models.iter().find(|m| m["id"] == settings["opencodeModel"] && m["available"] == json!(true)).cloned();
        if c.exe.is_none() {
            return Err(c.error.clone().unwrap_or_default());
        }
        let Some(m) = m else { return Err(t("en103.main.opencode.unusable", &[])) };
        if super::ai_common::truthy(settings.get("opencodeFreeOnly")) && m["free"] != json!(true) {
            return Err(t("en103.main.opencode.freeOnly", &[]));
        }
        if m["tools"] != json!(true) {
            return Err(t("en103.main.opencode.noTools", &[]));
        }
        let v = settings.get("opencodeVariant");
        if super::ai_common::truthy(v) && !m["variants"].as_array().is_some_and(|a| a.contains(v.unwrap())) {
            return Err(t("en103.main.opencode.reasoning", &[]));
        }
        Ok((c, m))
    }
}
