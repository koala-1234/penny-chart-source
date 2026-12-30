//! Port of the data part of history-packs.cjs: the pack list from history-packs.json and the rules that map its Korean
//! "as of"/source notes to translation keys. The translation itself (`L()` from main-locale) stays in the JS proxy because
//! it reads the app language from Electron's userData.
use anyhow::{anyhow, Result};
use serde_json::{json, Map, Value};
use std::fs;
use std::path::Path;

pub fn load(file: &Path) -> Result<Vec<Value>> {
    let v: Value = serde_json::from_str(&fs::read_to_string(file)?)?;
    v.as_array().cloned().ok_or_else(|| anyhow!("history-packs.json is not an array"))
}

/// `{key, values?}` for a note that has a translation, or null (keep the text).
fn note(text: &str, kind: &str) -> Value {
    if kind == "asOf" {
        if text == "앱 내장 종목표" {
            return json!({"key": "historyPacks.asOf.builtIn"});
        }
        // /^(\d{4}-\d{2}-\d{2}) 조회$/
        if let Some(date) = text.strip_suffix(" 조회") {
            let b = date.as_bytes();
            if b.len() == 10 && b[4] == b'-' && b[7] == b'-' && b.iter().enumerate().all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit()) {
                return json!({"key": "historyPacks.asOf.retrieved", "values": {"date": date}});
            }
        }
    } else {
        let key = match text {
            "KRX 상장종목" => "historyPacks.source.krx",
            "토스 시장지표" => "historyPacks.source.toss",
            "미국 상장 ETF" => "historyPacks.source.usEtf",
            _ => return Value::Null,
        };
        return json!({"key": key});
    }
    Value::Null
}

/// Per pack: `{id, nameKey, asOf: {key,values?}|null, source: {key}|null}`; the proxy fills in the translated texts.
pub fn label_plan(packs: &[Value]) -> Vec<Value> {
    packs
        .iter()
        .map(|p| {
            let s = |k: &str| p.get(k).and_then(|v| v.as_str()).unwrap_or("");
            json!({"id": p["id"], "nameKey": format!("backtestLab.pack.{}", s("id")), "asOf": note(s("asOf"), "asOf"), "source": note(s("source"), "source")})
        })
        .collect()
}

/// `relabel(state)` for the `sources` array of a saved download job: pack entries without `symbols`, in the current names.
/// None when the state is left alone (no sources, or one of them is not a known pack).
pub fn relabel_sources(sources: &Value, meta: &[Value]) -> Option<(Vec<Value>, String)> {
    let list = sources.as_array().filter(|l| !l.is_empty())?;
    let mut out = vec![];
    for s in list {
        let id = s.get("id")?;
        let p = meta.iter().find(|m| m.get("id") == Some(id))?;
        let mut o: Map<String, Value> = p.as_object()?.clone();
        o.shift_remove("symbols");
        out.push(Value::Object(o));
    }
    let label = out.iter().map(|p| p.get("name").map(|n| n.as_str().map(String::from).unwrap_or_else(|| n.to_string())).unwrap_or_default()).collect::<Vec<_>>().join(" + ");
    Some((out, label))
}
