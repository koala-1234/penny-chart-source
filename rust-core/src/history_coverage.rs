//! Port of the state and persistence parts of history-coverage.cjs (HistoryCoverage).
//!
//! The worker loop (`run`) stays in the JS proxy: it is driven by JS callbacks (Toss paging, Alpaca `fetchRange`, the store's
//! flush and compaction) and mutates live task objects. Rust owns what is pure: the 24-month floor, the symbol check, reading
//! and atomically writing history-coverage.json, and the decision `ensure()` makes about one task.
use anyhow::Result;
use serde_json::{json, Value};
use std::fs;
use std::path::Path;

/// `Date.UTC(year, month - 24, 1) / 1000` for a UTC ms timestamp.
pub fn floor_of(now_ms: f64) -> f64 {
    let (y, m, _) = crate::history_store::util::civil_from_days((now_ms / 86_400_000.0).floor() as i64);
    let total = y * 12 + (m - 1) - 24;
    (crate::history_store::util::days_from_civil(total.div_euclid(12), total.rem_euclid(12) + 1, 1) * 86_400) as f64
}

/// `/^[0-9A-Z.-]{1,20}$/`
pub fn valid_symbol(s: &str) -> bool {
    (1..=20).contains(&s.len()) && s.bytes().all(|c| c.is_ascii_digit() || c.is_ascii_uppercase() || c == b'.' || c == b'-')
}

/// Tasks from the saved file: valid symbols only, a task that was `running` when the app stopped is `pending` again.
/// Like the JS loop, reading stops silently at the first entry that is not an object.
pub fn load_tasks(file: &Path) -> Vec<Value> {
    let mut out = vec![];
    let Ok(text) = fs::read_to_string(file) else { return out };
    let Ok(v) = serde_json::from_str::<Value>(&text) else { return out };
    let Some(list) = v.get("tasks").and_then(|t| t.as_array()) else { return out };
    for t in list {
        let Some(o) = t.as_object() else { break };
        if o.get("symbol").and_then(|s| s.as_str()).map_or(false, valid_symbol) {
            let mut t = t.clone();
            if t["status"] == "running" {
                t["status"] = json!("pending");
            }
            out.push(t);
        }
    }
    out
}

/// Symbols whose pending/error task still has a cursor: their minute originals are held back from compaction.
pub fn held_symbols(tasks: &[Value]) -> Vec<String> {
    tasks
        .iter()
        .filter(|t| matches!(t["status"].as_str(), Some("pending") | Some("error")) && !matches!(t.get("before"), None | Some(Value::Null)) && t["before"] != json!("") && t["before"] != json!(0))
        .filter_map(|t| t["symbol"].as_str().map(String::from))
        .collect()
}

/// `tasks_json` is the JSON text of the task array exactly as the JS side stringified it (no re-encoding: it is saved on every page).
pub fn save_tasks_raw(file: &Path, tasks_json: &str) -> Result<()> {
    if let Some(dir) = file.parent() {
        fs::create_dir_all(dir)?;
    }
    let tmp = file.with_file_name(format!("{}.tmp", file.file_name().unwrap().to_string_lossy()));
    fs::write(&tmp, format!("{{\"version\":1,\"tasks\":{}}}", tasks_json))?;
    fs::rename(&tmp, file)?;
    Ok(())
}

/// What `ensure(symbol)` does with the task of a symbol (after the symbol/enabled checks).
#[derive(Debug, PartialEq)]
pub enum Ensure {
    /// recently unavailable / recently failed: do nothing, do not start the worker
    Skip,
    /// a new task replaces (or creates) the stored one and the file is saved
    Create(Value),
    /// keep the stored task; its status is reset to `pending` when `reset` is true
    Keep { reset: bool },
}

pub fn ensure_step(existing: Option<&Value>, symbol: &str, now_ms: f64) -> Ensure {
    let floor = floor_of(now_ms);
    let checked = existing.and_then(|t| t.get("checkedAt")).and_then(|c| c.as_f64()).unwrap_or(0.0);
    let status = existing.and_then(|t| t["status"].as_str()).unwrap_or("");
    if status == "unavailable" && now_ms - checked < 86_400_000.0 {
        return Ensure::Skip;
    }
    if status == "error" && now_ms - checked < 60_000.0 {
        return Ensure::Skip;
    }
    let same_floor = existing.and_then(|t| t.get("floor")).and_then(|f| f.as_f64()) == Some(floor);
    if existing.is_none() || !same_floor {
        return Ensure::Create(json!({"symbol": symbol, "floor": floor as i64, "status": "pending", "before": null, "rows": 0, "pages": 0}));
    }
    Ensure::Keep { reset: status == "error" || status == "interrupted" }
}
