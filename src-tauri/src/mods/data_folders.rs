//! Port of `data-folders.cjs` (+ `rust-host/proxy/data-folders.cjs`): `data:export-folder`, `data:export-folder-choose`,
//! `data:export-folder-open`, and `export_folder` / `remember_export_folder` for other modules (bundle_files).
//! Folder logic is `penny_core::data_folders`. Differences: write / openPath error texts are Rust's / the opener's.
use super::main_locale::l;
use super::prefs_common::{documents, envelope, locked, show, Dialog, Kind};
use crate::ipc::{Ctx, Router};
use penny_core::data_folders::{self as core, Remember};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;

fn config(ctx: &Ctx) -> PathBuf {
    ctx.user_data.join("data-folders.json")
}

/// `exportFolder(app)`
pub fn export_folder(ctx: &Ctx) -> String {
    core::export_folder(&config(ctx), &documents(ctx))
}

/// `rememberExportFolder(app, folder)`: Err = the message the JS throws.
pub fn remember_export_folder(ctx: &Ctx, folder: &str) -> Result<String, String> {
    match core::remember_export_folder(&config(ctx), folder) {
        Remember::Ok => Ok(folder.to_string()),
        Remember::Check => Err(l("en103.main.folders.check")),
        Remember::Stat(code) if code == "ENOENT" => Err(format!("ENOENT: no such file or directory, stat '{folder}'")),
        Remember::Stat(_) => Err(format!("UNKNOWN: unknown error, stat '{folder}'")),
        Remember::Write(e) => Err(e),
    }
}

/// `await shell.openPath(p)`: "" or the error text. Nothing happens in the harness.
pub fn open_path(ctx: &Ctx, p: &str) -> String {
    if ctx.app.is_none() {
        return String::new();
    }
    match tauri_plugin_opener::open_path(p, None::<&str>) {
        Ok(()) => String::new(),
        Err(e) => e.to_string(),
    }
}

async fn run(ctx: &Ctx, win: u64, ch: &str) -> Result<Value, String> {
    if locked(ctx).await {
        return Err(l("en103.main.folders.locked"));
    }
    match ch {
        "data:export-folder" => Ok(json!({"path": export_folder(ctx)})),
        "data:export-folder-choose" => {
            let d = Dialog { kind: Kind::OpenFolder, title: l("en103.main.folders.exportTitle"), default_path: Some(export_folder(ctx)), filter: None };
            match show(ctx, win, d).await {
                None => Ok(json!({"canceled": true, "path": export_folder(ctx)})),
                Some(p) => Ok(json!({"path": remember_export_folder(ctx, &p)?})),
            }
        }
        _ => {
            let folder = export_folder(ctx);
            let e = open_path(ctx, &folder);
            if !e.is_empty() {
                return Err(e);
            }
            Ok(json!({"path": folder}))
        }
    }
}

pub fn register(r: &mut Router, _ctx: &Arc<Ctx>) {
    for ch in ["data:export-folder", "data:export-folder-choose", "data:export-folder-open"] {
        r.handle(ch, move |c| async move { Ok(envelope(run(&c.ctx, c.win, ch).await)) });
    }
}
