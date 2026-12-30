//! Port of `history-packs.cjs` (drop-in `rust-host/proxy/history-packs.cjs`): the pack list from history-packs.json with
//! names/notes translated once (JS translates at require time, so the language of the first use sticks for the process),
//! and `relabel(state)` for saved download jobs. Data rules live in `penny_core::history_packs`.
use super::main_locale::{l, t};
use serde_json::{Map, Value};
use std::sync::OnceLock;

static PACKS: OnceLock<(Vec<Value>, Vec<Value>)> = OnceLock::new();

/// history-packs.json lives in the app root (next to main.cjs)
fn file() -> std::path::PathBuf {
    crate::host::app_root().join("history-packs.json")
}

fn build() -> (Vec<Value>, Vec<Value>) {
    let raw = penny_core::history_packs::load(&file()).unwrap_or_default();
    let ids: Vec<Value> = raw.iter().map(|p| serde_json::json!({"id": p["id"], "asOf": p.get("asOf").cloned().unwrap_or(Value::Null), "source": p.get("source").cloned().unwrap_or(Value::Null)})).collect();
    let plan = penny_core::history_packs::label_plan(&ids);
    let packs: Vec<Value> = raw
        .iter()
        .zip(plan.iter())
        .map(|(p, pl)| {
            let mut o: Map<String, Value> = p.as_object().cloned().unwrap_or_default();
            o.insert("name".into(), Value::String(l(pl["nameKey"].as_str().unwrap_or(""))));
            if let Some(a) = pl.get("asOf").filter(|v| v.is_object()) {
                let vals: Vec<(String, String)> = a.get("values").and_then(|v| v.as_object()).map(|m| m.iter().map(|(k, v)| (k.clone(), v.as_str().unwrap_or("").to_string())).collect()).unwrap_or_default();
                let refs: Vec<(&str, String)> = vals.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
                o.insert("asOf".into(), Value::String(t(a["key"].as_str().unwrap_or(""), &refs)));
            }
            if let Some(s) = pl.get("source").filter(|v| v.is_object()) {
                o.insert("source".into(), Value::String(l(s["key"].as_str().unwrap_or(""))));
            }
            Value::Object(o)
        })
        .collect();
    let meta = packs
        .iter()
        .map(|p| {
            let mut o = p.as_object().cloned().unwrap_or_default();
            o.shift_remove("symbols");
            Value::Object(o)
        })
        .collect();
    (packs, meta)
}

/// The packs (`[{id, name, symbols, asOf, source, ...}]`), translated on first use.
pub fn packs() -> &'static [Value] {
    &PACKS.get_or_init(build).0
}
/// `packs.find(p=>p.id===id)`
pub fn pack(id: &str) -> Option<&'static Value> {
    packs().iter().find(|p| p.get("id").and_then(|v| v.as_str()) == Some(id))
}
pub fn symbols_of(p: &Value) -> Vec<String> {
    p.get("symbols").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|s| s.as_str().map(String::from)).collect()).unwrap_or_default()
}
/// `({symbols,...p})=>p`
pub fn without_symbols(p: &Value) -> Value {
    let mut o = p.as_object().cloned().unwrap_or_default();
    o.shift_remove("symbols");
    Value::Object(o)
}

/// `packs.relabel(state)`: a job saved by an earlier run shows its pack names in the current language.
pub fn relabel(state: Map<String, Value>) -> Map<String, Value> {
    let Some(src) = state.get("sources") else { return state };
    if !src.as_array().is_some_and(|a| !a.is_empty()) {
        return state;
    }
    match penny_core::history_packs::relabel_sources(src, &PACKS.get_or_init(build).1) {
        Some((sources, label)) => {
            let mut s = state;
            s.insert("sources".into(), Value::Array(sources));
            s.insert("label".into(), Value::String(label));
            s
        }
        None => state,
    }
}
