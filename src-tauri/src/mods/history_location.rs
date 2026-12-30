//! Port of `history-location.cjs` (+ `rust-host/proxy/history-location.cjs`). It has no IPC channels of its own
//! (`history:location*` / `history:retention*` belong to toss-backend); these are the functions main.cjs and toss-backend
//! call: `resolve_root` (with the first-run folder dialog), `schedule`, `read_config`, `has_existing_data`,
//! `read_install_choice`, `read_retention`, `write_retention`. File logic is `penny_core::history_location`.
//! main.rs wiring: before the first window, `resolve_root(Some(&app), &user_data, interactive, None)`; on
//! `Err(Cancelled(msg))` the JS called `app.quit()` and threw (code HISTORY_SETUP_CANCELLED): main.rs must exit the app.
//! Differences: fs error texts are Rust's; the console.warn of a failed move goes to the host log.
#![allow(dead_code)] // pub API for later Rust callers (main.rs, toss-backend)
use super::main_locale::l;
use super::prefs_common::{show_blocking, Dialog, Kind};
use crate::ipc::{Ctx, Router};
use penny_core::history_location as core;
use serde_json::{json, Value};
use std::sync::Arc;

pub const SUB: &str = core::SUB;

#[derive(Debug)]
pub enum ResolveError {
    /// The user closed the first-run folder dialog: quit the app (message for the log).
    Cancelled(String),
    /// An fs call threw (the JS let the error escape resolveRoot).
    Fs(String),
}

pub fn read_config(user_data: &str) -> Option<Value> {
    core::read_config(user_data)
}
pub fn has_existing_data(root: &str) -> bool {
    core::has_existing_data(root)
}
pub fn read_install_choice(root: &str) -> Option<String> {
    core::read_install_choice(root)
}
pub fn read_retention(user_data: &str) -> u8 {
    core::read_retention(user_data)
}
/// `writeRetention(app, level)`: `level` is `Number(level)` of the caller's value.
pub fn write_retention(user_data: &str, level: f64) -> Result<u8, String> {
    core::write_retention(user_data, level)
}
/// `schedule(app, {from, to, move})`
pub fn schedule(user_data: &str, opts: &Value) -> Result<(), String> {
    core::schedule(user_data, opts)
}

/// `resolveRoot({app, dialog, interactive, existing})`: the folder that holds chart-history-v1.
/// `existing` None = hasExistingData(userData) like the JS default parameter.
pub fn resolve_root(app: Option<&tauri::AppHandle>, user_data: &str, interactive: bool, existing: Option<bool>) -> Result<String, ResolveError> {
    let mut cfg = core::resolve_prepare(user_data, existing).map_err(ResolveError::Fs)?;
    if cfg.is_none() && interactive {
        let d = Dialog { kind: Kind::OpenFolder, title: l("en103.main.histLoc.title"), default_path: Some(user_data.to_string()), filter: None };
        // Cancel leaves this setup pending. It never silently starts a large download.
        let Some(picked) = show_blocking(app, d) else { return Err(ResolveError::Cancelled(l("en103.main.histLoc.cancel"))) };
        let c = json!({"root": picked});
        core::write_config(user_data, &c).map_err(ResolveError::Fs)?;
        cfg = Some(c);
    }
    let (root, warn) = core::resolve_finish(user_data, cfg).map_err(ResolveError::Fs)?;
    if let Some(w) = warn {
        crate::host::log(&w);
    }
    Ok(root)
}

pub fn register(r: &mut Router, ctx: &Arc<Ctx>) {
    // contract harness only: the module's functions, compared with history-location.cjs
    if ctx.app.is_some() {
        return;
    }
    r.handle("__test:history-location", |c| async move {
        let user = c.ctx.user_data.to_string_lossy().into_owned();
        let op = c.arg(0).as_str().unwrap_or("").to_string();
        let a = crate::ipc::unwrap(c.arg(1).clone());
        let res: Result<Value, Value> = match op.as_str() {
            "resolveRoot" => {
                let existing = a.get("existing").and_then(|v| v.as_bool());
                let interactive = super::prefs_common::truthy(a.get("interactive"));
                match resolve_root(None, &user, interactive, existing) {
                    Ok(r) => Ok(json!(r)),
                    Err(ResolveError::Cancelled(m)) => Err(json!({"message": m, "code": "HISTORY_SETUP_CANCELLED", "quit": true})),
                    Err(ResolveError::Fs(m)) => Err(json!({"message": m})),
                }
            }
            "schedule" => schedule(&user, &a).map(|_| Value::Null).map_err(|m| json!({"message": m})),
            "readConfig" => Ok(read_config(&user).unwrap_or(Value::Null)),
            "hasExistingData" => Ok(json!(has_existing_data(a.as_str().unwrap_or(&user)))),
            "readInstallChoice" => Ok(read_install_choice(a.as_str().unwrap_or(&user)).map(Value::String).unwrap_or(Value::Null)),
            "readRetention" => Ok(json!(read_retention(&user))),
            "writeRetention" => write_retention(&user, penny_core::app_preferences::jsjson::to_number(Some(&a))).map(|v| json!(v)).map_err(|m| json!({"message": m})),
            _ => Err(json!({"message": "unknown op"})),
        };
        Ok(match res {
            Ok(v) => json!({"ok": true, "value": crate::ipc::wrap(v)}),
            Err(e) => json!({"ok": false, "error": e}),
        })
    });
}
