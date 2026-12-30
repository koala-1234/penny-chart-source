//! Port of watch-store.cjs: read the watchlist file, creating it from the default seed or a legacy file.
//! The macro catalog (names of market-widgets CATALOG) is passed in by the proxy because those names are translated in JS.
use anyhow::{bail, Result};
use serde_json::{json, Map, Value};
use std::fs;
use std::io::Write;
use std::path::Path;

pub const E_FORMAT: &str = "@@en103.main.watchStore.format";
const COLORS: [&str; 11] = ["red", "orange", "green", "blue", "purple", "yellow", "teal", "pink", "none", "crypto", "macro"];

/// watch-defaults.cjs seed for "no saved watchlist".
fn seed_default() -> Value {
    json!({
        "items": [{"symbol": "005930", "name": "삼성전자", "label": "삼성전자", "color": "red"}],
        "names": {"red": "북마크"},
        "groupOrder": COLORS,
        "removedGroups": COLORS.iter().filter(|c| **c != "red").collect::<Vec<_>>(),
        "groupsVersion": 1,
        "seededVersion": 3
    })
}

/// A macro bookmark that lost its market mark through an older sync is a macro item again; a stock named otherwise is left alone.
fn repair_macro(v: &mut Value, catalog: &Map<String, Value>) {
    let Some(items) = v.get_mut("items").and_then(|i| i.as_array_mut()) else { return };
    for i in items {
        let Some(o) = i.as_object_mut() else { continue };
        let falsy = match o.get("market") {
            None | Some(Value::Null) | Some(Value::Bool(false)) => true,
            Some(Value::String(s)) => s.is_empty(),
            Some(Value::Number(n)) => n.as_f64() == Some(0.0),
            _ => false,
        };
        if !falsy {
            continue;
        }
        let Some(sym) = o.get("symbol").and_then(|s| s.as_str()) else { continue };
        let Some(info) = catalog.get(sym) else { continue };
        let name = o.get("name");
        if name == info.get("name") || name == o.get("symbol") {
            o.insert("market".into(), json!("MACRO"));
        }
    }
}

fn load(file: &Path, catalog: &Map<String, Value>) -> Result<Value> {
    let mut v: Value = crate::user_json::parse(&fs::read_to_string(file)?)?;
    if !v.get("items").map_or(false, |i| i.is_array()) {
        bail!(E_FORMAT);
    }
    repair_macro(&mut v, catalog);
    Ok(v)
}

/// `catalog`: {symbol: {name}} (only the name is used). Errors: E_FORMAT (the proxy localizes it), I/O and JSON errors.
pub fn read_watch(file: &Path, legacy: Option<&Path>, catalog: &Map<String, Value>) -> Result<Value> {
    if file.exists() {
        return load(file, catalog);
    }
    let watch = match legacy {
        Some(l) if l.exists() => Some(load(l, catalog)?),
        _ => None,
    };
    let initial = watch.unwrap_or_else(seed_default);
    if let Some(dir) = file.parent() {
        fs::create_dir_all(dir)?;
    }
    match fs::OpenOptions::new().write(true).create_new(true).open(file) {
        Ok(mut f) => f.write_all(serde_json::to_string(&initial)?.as_bytes())?,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e.into()),
    }
    load(file, catalog)
}
