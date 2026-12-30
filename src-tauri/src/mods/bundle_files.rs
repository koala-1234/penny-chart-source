//! Port of `bundle-files.cjs` (+ `rust-host/proxy/bundle-files.cjs`): `bundle:save`, `bundle:open`, `bundle:files-get`,
//! `bundle:stage`, `bundle:pending-storage`; `apply_pending_files(user_data)` for the start of the app (main.cjs called
//! applyPendingFiles right after userData was known, before any module read its settings). File logic is
//! `penny_core::bundle_files`; dialogs use tauri_plugin_dialog (harness: canceled unless PENNY_TEST_DIALOG_PATH).
//! Differences: `bundle:save` with text that is not JSON fails with "Unexpected token in JSON" instead of V8's exact
//! SyntaxError text; fs error texts are Rust's. The security lock is read through the sidecar (prefs_common::locked).
use super::data_folders::{export_folder, remember_export_folder};
use super::main_locale::l;
use super::prefs_common::{arg, basename, dirname, envelope, len16, locked, or_empty, show, Dialog, Kind};
use crate::ipc::{wrap, Ctx, Router};
use penny_core::bundle_files as core;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;

/// `applyPendingFiles(root)`
pub fn apply_pending_files(user_data: &Path) {
    core::apply_pending_files(user_data)
}

/// String(name||'Penny-settings').replace(/[^\w.\-가-힣 ]/g,'_').slice(0,60)
fn file_stem(name: Option<&Value>) -> String {
    let s = match name {
        Some(v) if super::prefs_common::truthy(Some(v)) => crate::jsutil::js_string(v),
        _ => "Penny-settings".into(),
    };
    let mut out = String::new();
    for c in s.chars() {
        let keep = c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-' | ' ') || ('\u{AC00}'..='\u{D7A3}').contains(&c);
        if keep {
            out.push(c);
        } else {
            // the regex runs per UTF-16 unit: a character outside the BMP becomes two '_'
            for _ in 0..c.len_utf16() {
                out.push('_');
            }
        }
    }
    out.chars().take(60).collect()
}

fn is_obj(v: Option<&Value>) -> bool {
    matches!(v, Some(Value::Object(m)) if !(m.len() == 1 && m.keys().next().is_some_and(|k| k.starts_with('$'))))
}

async fn run(ctx: &Ctx, win: u64, ch: &str, p: Value) -> Result<Value, String> {
    if locked(ctx).await {
        return Err(l("en103.main.bundle.locked"));
    }
    let root = ctx.user_data.clone();
    let exts: &[&str] = &["json"];
    match ch {
        "bundle:save" => {
            let text = match p.get("text") {
                Some(Value::String(t)) if len16(t) <= 64 * 1024 * 1024 => t.clone(),
                _ => return Err(l("en103.main.bundle.badContent")),
            };
            if core::parse(&text).is_none() {
                return Err("Unexpected token in JSON".into());
            }
            let default = Path::new(&export_folder(ctx)).join(format!("{}.penny-bundle.json", file_stem(p.get("name")))).to_string_lossy().into_owned();
            let d = Dialog { kind: Kind::Save, title: l("en103.main.bundle.saveTitle"), default_path: Some(default), filter: Some((l("en103.main.bundle.filter"), exts)) };
            let Some(file) = show(ctx, win, d).await else { return Ok(json!({"canceled": true})) };
            std::fs::write(&file, text.as_bytes()).map_err(|e| e.to_string())?;
            remember_export_folder(ctx, &dirname(&file))?;
            Ok(json!({"saved": file}))
        }
        "bundle:open" => {
            let d = Dialog { kind: Kind::OpenFile, title: l("en103.main.bundle.openTitle"), default_path: None, filter: Some((l("en103.main.bundle.filter"), exts)) };
            let Some(file) = show(ctx, win, d).await else { return Ok(json!({"canceled": true})) };
            let meta = std::fs::metadata(&file).map_err(|e| e.to_string())?;
            if meta.len() > 64 * 1024 * 1024 {
                return Err(l("en103.main.bundle.fileBig"));
            }
            let bytes = std::fs::read(&file).map_err(|e| e.to_string())?;
            Ok(json!({"text": String::from_utf8_lossy(&bytes), "name": basename(&file)}))
        }
        "bundle:files-get" => Ok(wrap(core::collect_files(&root))),
        "bundle:stage" => {
            let (storage, files) = (p.get("storage"), p.get("files"));
            if !is_obj(storage) || !is_obj(files) {
                return Err(l("en103.main.bundle.badImport"));
            }
            let replace = p.get("mode").and_then(|m| m.as_str()) == Some("replace");
            let iso = penny_core::app_preferences::jsjson::iso_now();
            let s = core::stage_text(storage.unwrap(), files.unwrap(), replace, &iso).ok_or_else(|| l("en103.main.bundle.badImport"))?;
            if len16(&s.text) > 48 * 1024 * 1024 {
                return Err(l("en103.main.bundle.importBig"));
            }
            std::fs::write(root.join(core::PENDING), s.text.as_bytes()).map_err(|e| e.to_string())?;
            Ok(json!({"files": s.files, "storage": s.storage}))
        }
        _ => Ok(core::take_pending_storage(&root).map(wrap).unwrap_or(Value::Null)),
    }
}

pub fn register(r: &mut Router, ctx: &Arc<Ctx>) {
    for ch in ["bundle:save", "bundle:open", "bundle:files-get", "bundle:stage", "bundle:pending-storage"] {
        r.handle(ch, move |c| async move {
            let p = or_empty(arg(&c.args, 0));
            Ok(envelope(run(&c.ctx, c.win, ch, p).await))
        });
    }
    // contract harness only: applyPendingFiles is called by main.rs at start, not over IPC
    if ctx.app.is_none() {
        r.handle("__test:bundle-apply-pending", |c| async move {
            apply_pending_files(&c.ctx.user_data);
            Ok(Value::Null)
        });
    }
}
