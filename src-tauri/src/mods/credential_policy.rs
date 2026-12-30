//! Port of `credential-policy.cjs`: `credential_field`, `sanitize`, `wipe` and `FILES` (used by vault, transfer,
//! bundle-files, lan-sync owner unlink). No channels. `wipe` rewrites the files with `JSON.stringify` (JS number form).
//! Difference: JSON parse error texts are serde_json's.
use super::ui_common::{js_stringify, write_atomic};
use serde_json::{json, Map, Value};
use std::path::Path;

pub const FILES: [&str; 10] = [
    "fmp-settings.json", "settings.json", "broker-settings.json", "alpaca.json", "ai-settings.json", "grok-settings.json", "grok-connection.json",
    "discord-settings.json", "coinflow-settings.json", "dart-settings.json",
];

/// JS `/(?:secret|...|api.?key|...)/i` (non-unicode /i: only ASCII letters fold).
pub fn credential_field(k: &str) -> bool {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| {
        regex::Regex::new(r"secret|token|password|encrypted|webhook|clientid|accountseq|api[^\n\r\u{2028}\u{2029}]?key|appkey|accesskey|privatekey|keyid|accountnumber").unwrap()
    });
    re.is_match(&k.to_ascii_lowercase())
}

/// `sanitize(value, key)`
pub fn sanitize(value: &Value, key: &str) -> Value {
    if credential_field(key) {
        return if value.is_boolean() { json!(false) } else { json!("") };
    }
    match value {
        Value::String(s) if s.starts_with("enc:") => json!(""),
        Value::Array(a) => Value::Array(a.iter().map(|v| sanitize(v, "")).collect()),
        Value::Object(o) => {
            if o.contains_key("$openalgoSecret") {
                return json!("");
            }
            Value::Object(o.iter().map(|(k, v)| (k.clone(), sanitize(v, k))).collect::<Map<_, _>>())
        }
        v => v.clone(),
    }
}

/// `wipe(root)`
/// A damaged file is emptied and an error on one file does not stop the others.
pub fn wipe(root: &Path) -> Result<(), String> {
    let mut failed = None;
    for name in FILES {
        if let Err(e) = wipe_file(root, name) {
            failed.get_or_insert(e);
        }
    }
    failed.map_or(Ok(()), Err)
}

fn wipe_file(root: &Path, name: &str) -> Result<(), String> {
    {
        let file = root.join(name);
        if !file.exists() {
            return Ok(());
        }
        let bytes = std::fs::read(&file).map_err(|e| e.to_string())?;
        let v = serde_json::from_slice::<Value>(&bytes).ok().filter(|v| v.is_object() || v.is_array()).unwrap_or_else(|| json!({}));
        let mut next = sanitize(&v, "");
        if let Some(o) = next.as_object_mut() {
            match name {
                "settings.json" => {
                    o.insert("liveOrdersEnabled".into(), json!(false));
                    o.insert("mockMode".into(), json!(true));
                }
                "ai-settings.json" => {
                    o.insert("aiTradingEnabled".into(), json!(false));
                }
                "discord-settings.json" => {
                    o.insert("enabled".into(), json!(false));
                }
                _ => {}
            }
        }
        write_atomic(&file, ".wipe", &js_stringify(&next))?;
    }
    Ok(())
}

pub fn register(r: &mut crate::ipc::Router, ctx: &std::sync::Arc<crate::ipc::Ctx>) {
    if !super::ui_common::harness(ctx) {
        return;
    }
    r.handle("__s10ui:cred", |c| async move {
        let f = c.arg(0).as_str().unwrap_or("").to_string();
        let a = crate::ipc::unwrap(c.arg(1).clone());
        let r = match f.as_str() {
            "sanitize" => Ok(sanitize(&a, "")),
            "credentialField" => Ok(json!(credential_field(&crate::jsutil::js_string(&a)))),
            "wipe" => wipe(Path::new(a.as_str().unwrap_or(""))).map(|_| Value::Null),
            "FILES" => Ok(json!(FILES)),
            _ => Err("unknown".into()),
        };
        Ok(super::ui_common::envelope(r))
    });
}
