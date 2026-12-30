//! Port of `grok-settings.cjs`: the xAI key store (`grok-connection.json`, `{"encrypted": base64(DPAPI)|null}`).
//! No channels of its own; agent-bridge uses it (STAGE10-TODO(agent-bridge): `grok:*` channels call `GrokSettings`).
//! safeStorage = `ui_common` DPAPI (same raw CryptProtectData format as the sidecar). Ciphertext is random, so the
//! contract test compares the decrypted file contents.
//! Known differences: a stored key that cannot be opened yet (key vault still locked: the routes register before the
//! passphrase window) is tried again at every use, and an empty key is refused (`locked` text) while it stays closed,
//! so the stored one is never replaced by nothing. The JS reads it once, after the unlock.
use super::main_locale::t;
use super::ui_common::{b64, decrypt_string, encrypt_string, encryption_available, from_b64, js_stringify, js_trim, write_atomic};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Mutex;

pub struct GrokSettings {
    file: PathBuf,
    key: Mutex<String>,
    /// the stored blob that did not open yet (None = nothing stored, or it is in `key`)
    sealed: Mutex<Option<String>>,
}

/// the sealed key in the file
fn stored(file: &std::path::Path) -> Option<String> {
    penny_core::user_json::read(file).and_then(|v| v.get("encrypted").filter(|e| !super::ui_common::falsy(e)).map(crate::jsutil::js_string))
}

impl GrokSettings {
    pub fn new(file: PathBuf) -> GrokSettings {
        let sealed = stored(&file);
        let s = GrokSettings { file, key: Mutex::new(String::new()), sealed: Mutex::new(sealed) };
        s.open();
        s
    }
    /// Opens the stored key if that was not possible before; false = it is still closed.
    fn open(&self) -> bool {
        let mut sealed = self.sealed.lock().unwrap();
        let Some(enc) = sealed.as_ref() else { return true };
        let Some(k) = encryption_available().then(|| decrypt_string(&from_b64(enc)).ok()).flatten() else {
            if stored(&self.file).as_ref() == Some(enc) {
                return false;
            }
            *sealed = None; // wiped meanwhile (credential wipe, vault reset)
            return true;
        };
        *self.key.lock().unwrap() = k;
        *sealed = None;
        true
    }
    fn env_key() -> String {
        std::env::var("XAI_API_KEY").unwrap_or_default()
    }
    /// `key()`: saved key, else `XAI_API_KEY`.
    pub fn key(&self) -> String {
        self.open();
        let k = self.key.lock().unwrap().clone();
        if k.is_empty() {
            Self::env_key()
        } else {
            k
        }
    }
    pub fn status(&self) -> Value {
        json!({"connected": !self.key().is_empty(), "encryptionAvailable": encryption_available(), "model": "grok-4.7"})
    }
    pub fn save(&self, value: &Value) -> Result<Value, String> {
        static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
        let re = RE.get_or_init(|| regex::Regex::new(r"^[A-Za-z0-9_-]{12,500}$").unwrap());
        let ok = value.as_str().is_some_and(|v| crate::jsutil::len16(v) <= 500 && (v.is_empty() || re.is_match(js_trim(v))));
        if !ok {
            return Err(t("en103.main.grokSet.key", &[]));
        }
        let next = js_trim(value.as_str().unwrap()).to_string();
        if next.is_empty() && !self.open() {
            return Err(t("ui.434f0a2c87b2", &[]));
        }
        if !next.is_empty() && !encryption_available() {
            return Err(t("en103.main.grokSet.safe", &[]));
        }
        if let Some(d) = self.file.parent() {
            std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
        }
        let enc = if next.is_empty() { Value::Null } else { json!(b64(&encrypt_string(&next)?)) };
        write_atomic(&self.file, ".tmp", &js_stringify(&json!({"encrypted": enc})))?;
        *self.sealed.lock().unwrap() = None;
        *self.key.lock().unwrap() = next;
        Ok(self.status())
    }
}

pub fn register(r: &mut crate::ipc::Router, ctx: &std::sync::Arc<crate::ipc::Ctx>) {
    if !super::ui_common::harness(ctx) {
        return;
    }
    static STORES: std::sync::OnceLock<Mutex<Vec<(String, std::sync::Arc<GrokSettings>)>>> = std::sync::OnceLock::new();
    r.handle("__s10ui:grok", |c| async move {
        let f = c.arg(0).as_str().unwrap_or("").to_string();
        let file = c.arg(1).as_str().unwrap_or("").to_string();
        let a = crate::ipc::unwrap(c.args.get(2).cloned().unwrap_or(Value::Null));
        let s = {
            let mut g = STORES.get_or_init(|| Mutex::new(vec![])).lock().unwrap();
            if f == "create" {
                g.retain(|(p, _)| *p != file);
            }
            match g.iter().find(|(p, _)| *p == file) {
                Some((_, s)) => s.clone(),
                None => {
                    let s = std::sync::Arc::new(GrokSettings::new(PathBuf::from(&file)));
                    g.push((file.clone(), s.clone()));
                    s
                }
            }
        };
        let r = match f.as_str() {
            "create" | "status" => Ok(s.status()),
            "key" => Ok(json!(s.key())),
            "save" => s.save(&a),
            _ => Err("unknown".into()),
        };
        Ok(super::ui_common::envelope(r))
    });
}
