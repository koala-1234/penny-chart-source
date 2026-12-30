//! Port of `ai-settings.cjs`: `read_codex_defaults` (model scalars of ~/.codex/config.toml), `normalize`, and the
//! settings store (`ai-settings.json`, `JSON.stringify(next,null,2)`). No channels of its own: agent-bridge registers
//! them and will call `Settings` (STAGE10-TODO(agent-bridge): wire `ai:settings*` channels there).
//! Difference: in `save`, a key whose value is `undefined` counts as absent (the JS spread would reset it).
use super::main_locale::t;
use super::ui_common::{falsy, js_stringify_pretty, num, to_number, write_atomic};
use crate::jsutil::js_string;
use serde_json::{json, Map, Value};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

const REASONING: [&str; 7] = ["", "low", "medium", "high", "xhigh", "max", "ultra"];

fn re(p: &'static str, c: &'static OnceLock<regex::Regex>) -> &'static regex::Regex {
    c.get_or_init(|| regex::Regex::new(p).unwrap())
}

/// `readCodexDefaults(text)`
pub fn read_codex_defaults(text: &str) -> Map<String, Value> {
    static SEC: OnceLock<regex::Regex> = OnceLock::new();
    static KV: OnceLock<regex::Regex> = OnceLock::new();
    let mut sections: Vec<(String, Map<String, Value>)> = vec![(String::new(), Map::new())];
    let mut section = String::new();
    for raw in text.split('\n') {
        let raw = raw.strip_suffix('\r').unwrap_or(raw);
        let line = super::ui_common::js_trim(raw);
        if line.starts_with('[') {
            section = re(r"^\[([^\]]+)\]", &SEC).captures(line).map(|c| c[1].to_string()).unwrap_or_else(|| "?".into());
            if !sections.iter().any(|(n, _)| *n == section) {
                sections.push((section.clone(), Map::new()));
            }
            continue;
        }
        let Some(m) = re(
            r#"^(model|model_reasoning_effort|profile|model_provider)\s*=\s*("(?:[^"\\]|\\[^\n\r\u{2028}\u{2029}])*"|'[^']*')\s*(?:#[^\n\r\u{2028}\u{2029}]*)?$"#,
            &KV,
        )
        .captures(line) else {
            continue;
        };
        let v = &m[2];
        let val = if v.starts_with('"') {
            match serde_json::from_str::<String>(v) {
                Ok(s) => s,
                Err(_) => continue,
            }
        } else {
            v[1..v.len() - 1].to_string()
        };
        if let Some((_, map)) = sections.iter_mut().find(|(n, _)| *n == section) {
            map.insert(m[1].to_string(), json!(val));
        }
    }
    let root = sections[0].1.clone();
    let mut out = root.clone();
    if let Some(p) = root.get("profile").filter(|v| !falsy(v)) {
        let name = format!("profiles.{}", js_string(p));
        if let Some((_, prof)) = sections.iter().find(|(n, _)| *n == name) {
            for (k, v) in prof {
                out.insert(k.clone(), v.clone());
            }
        }
    }
    out
}

fn s_or(v: &Value, k: &str, d: &str) -> String {
    match v.get(k) {
        Some(x) if !falsy(x) => js_string(x),
        _ => d.to_string(),
    }
}

/// `normalize(value)`
pub fn normalize(value: &Value) -> Result<Value, String> {
    static MODEL: OnceLock<regex::Regex> = OnceLock::new();
    static OC: OnceLock<regex::Regex> = OnceLock::new();
    static VAR: OnceLock<regex::Regex> = OnceLock::new();
    let model_re = re(r"^[a-zA-Z0-9][a-zA-Z0-9._:/-]{0,119}$", &MODEL);
    let model = super::ui_common::js_trim(&s_or(value, "codexModel", "")).to_string();
    let reasoning = s_or(value, "codexReasoning", "");
    if !model.is_empty() && !model_re.is_match(&model) {
        return Err(t("en103.main.aiset.model", &[]));
    }
    if !REASONING.contains(&reasoning.as_str()) {
        return Err(t("en103.main.aiset.reasoning", &[]));
    }
    let trading = value.get("aiTradingEnabled") == Some(&json!(true));
    let n = |k: &str, d: f64| match value.get(k) {
        Some(x) if !x.is_null() => to_number(x),
        _ => d,
    };
    let (krw, usd) = (n("aiMaxKRW", 1000000.0), n("aiMaxUSD", 1000.0));
    if !krw.is_finite() || krw <= 0.0 || !usd.is_finite() || usd <= 0.0 {
        return Err(t("en103.main.aiset.limit", &[]));
    }
    let oc_model = super::ui_common::js_trim(&s_or(value, "opencodeModel", "opencode/muse-spark-1.3-contributor-free")).to_string();
    let claude = super::ui_common::js_trim(&s_or(value, "claudeModel", "")).to_string();
    let variant = super::ui_common::js_trim(&s_or(value, "opencodeVariant", "")).to_string();
    if !re(r"^[a-zA-Z0-9][a-zA-Z0-9._:/-]{0,199}$", &OC).is_match(&oc_model)
        || (!claude.is_empty() && !model_re.is_match(&claude))
        || (!variant.is_empty() && !re(r"^[a-zA-Z0-9_-]{1,40}$", &VAR).is_match(&variant))
    {
        return Err(t("en103.main.aiset.modelOrReasoning", &[]));
    }
    let engine = s_or(value, "aiEngine", "");
    if !["", "codex", "claude", "opencode", "grok", "grok-cli"].contains(&engine.as_str()) {
        return Err(t("en103.main.aiset.conn", &[]));
    }
    let grok_r = s_or(value, "grokReasoning", "");
    let claude_r = s_or(value, "claudeReasoning", "");
    if !["", "low", "medium", "high", "xhigh"].contains(&grok_r.as_str()) || !["", "low", "medium", "high", "xhigh", "max"].contains(&claude_r.as_str()) {
        return Err(t("en103.main.aiset.reasoning", &[]));
    }
    Ok(json!({
        "codexModel": model, "codexReasoning": reasoning, "claudeModel": claude, "claudeReasoning": claude_r,
        "opencodeModel": oc_model, "opencodeVariant": variant, "opencodeFreeOnly": value.get("opencodeFreeOnly") != Some(&json!(false)),
        "aiEngine": engine, "grokModel": "grok-4.7", "grokReasoning": grok_r, "aiTradingEnabled": trading, "aiMaxKRW": num(krw), "aiMaxUSD": num(usd)
    }))
}

/// `createSettings(file)`
pub struct Settings {
    file: PathBuf,
    state: Mutex<Value>,
}
impl Settings {
    pub fn new(file: PathBuf) -> Settings {
        let mut state = normalize(&json!({})).unwrap();
        if let Some(s) = penny_core::user_json::read_with(&file, |v| normalize(&v).ok()) {
            state = s;
        }
        Settings { file, state: Mutex::new(state) }
    }
    pub fn get(&self) -> Value {
        self.state.lock().unwrap().clone()
    }
    pub fn save(&self, value: &Value) -> Result<Value, String> {
        let mut g = self.state.lock().unwrap();
        let mut merged = g.as_object().cloned().unwrap_or_default();
        if let Some(o) = value.as_object() {
            for (k, v) in o {
                merged.insert(k.clone(), v.clone());
            }
        }
        let next = normalize(&Value::Object(merged))?;
        if let Some(d) = self.file.parent() {
            std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
        }
        write_atomic(&self.file, ".tmp", &js_stringify_pretty(&next))?;
        *g = next.clone();
        Ok(next)
    }
    /// `effective(defaults)` with `read_codex_defaults` output.
    pub fn effective(&self, defaults: &Value) -> Value {
        let s = self.get();
        let d = |k: &str| defaults.get(k).filter(|v| !falsy(v)).cloned();
        let sm = s.get("codexModel").filter(|v| !falsy(v)).cloned();
        let sr = s.get("codexReasoning").filter(|v| !falsy(v)).cloned();
        json!({
            "model": sm.clone().or(d("model")).unwrap_or(Value::Null),
            "reasoning": sr.clone().or(d("model_reasoning_effort")).unwrap_or(Value::Null),
            "modelSource": if sm.is_some() { "app" } else if d("model").is_some() { "codex" } else { "default" },
            "reasoningSource": if sr.is_some() { "app" } else if d("model_reasoning_effort").is_some() { "codex" } else { "default" },
            "provider": d("model_provider").unwrap_or(json!("openai")),
        })
    }
}

pub fn register(r: &mut crate::ipc::Router, ctx: &std::sync::Arc<crate::ipc::Ctx>) {
    if !super::ui_common::harness(ctx) {
        return;
    }
    // contract-test only: one store per file path, like createSettings(file)
    static STORES: OnceLock<Mutex<Vec<(String, std::sync::Arc<Settings>)>>> = OnceLock::new();
    r.handle("__s10ui:ai", |c| async move {
        let f = c.arg(0).as_str().unwrap_or("").to_string();
        let a = crate::ipc::unwrap(c.arg(1).clone());
        let store = |file: &str| {
            let mut g = STORES.get_or_init(|| Mutex::new(vec![])).lock().unwrap();
            if f == "create" {
                g.retain(|(p, _)| p != file);
            }
            if let Some((_, s)) = g.iter().find(|(p, _)| p == file) {
                return s.clone();
            }
            let s = std::sync::Arc::new(Settings::new(PathBuf::from(file)));
            g.push((file.to_string(), s.clone()));
            s
        };
        let file = c.arg(2).as_str().unwrap_or("").to_string();
        let r: Result<Value, String> = match f.as_str() {
            "readCodexDefaults" => Ok(Value::Object(read_codex_defaults(&js_string(&a)))),
            "normalize" => normalize(&a),
            "create" | "get" => Ok(store(&file).get()),
            "save" => store(&file).save(&a),
            "effective" => Ok(store(&file).effective(&a)),
            _ => Err("unknown".into()),
        };
        Ok(super::ui_common::envelope(r))
    });
}
