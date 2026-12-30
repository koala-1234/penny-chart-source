//! Shared helpers of the stage-10 "prefs" batch (app_preferences, layout_store, bundle_files, data_folders,
//! history_location): `{ok,data}` envelopes, the security-lock check, file dialogs, known folders.
//! In the headless contract harness (`ctx.app == None`) a dialog answers with `PENNY_TEST_DIALOG_PATH` when that is set,
//! else as canceled; `app.getPath('documents')` is `PENNY_PATH_DOCUMENTS` when set.
use crate::ipc::{is_undef, Ctx};
use serde_json::{json, Value};
use std::path::PathBuf;

pub fn ok(data: Value) -> Value {
    json!({"ok": true, "data": data})
}
pub fn fail(msg: impl Into<String>) -> Value {
    json!({"ok": false, "error": {"message": msg.into()}})
}
pub fn envelope(r: Result<Value, String>) -> Value {
    match r {
        Ok(v) => ok(v),
        Err(e) => fail(e),
    }
}

/// First argument as the JS sees it after the codec: `{$o:{..}}` unwrapped, undefined members dropped,
/// None for undefined / missing.
pub fn arg(args: &[Value], i: usize) -> Option<Value> {
    let v = args.get(i)?;
    if is_undef(v) {
        return None;
    }
    Some(crate::ipc::unwrap(v.clone()))
}

/// Own keys of a raw (still tagged) argument, also those whose value is undefined (`Object.hasOwn`).
pub fn own_keys(raw: Option<&Value>) -> Vec<String> {
    let Some(Value::Object(m)) = raw else { return vec![] };
    if m.len() == 1 {
        if let Some(Value::Object(inner)) = m.get("$o") {
            return inner.keys().cloned().collect();
        }
        if m.keys().next().is_some_and(|k| k.starts_with('$')) {
            return vec![]; // a tagged non-plain value (date, bytes, map ...)
        }
    }
    m.keys().cloned().collect()
}

/// JS truthiness.
pub fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

/// `p||{}`
pub fn or_empty(v: Option<Value>) -> Value {
    match v {
        Some(x) if truthy(Some(&x)) => x,
        _ => json!({}),
    }
}

/// Node's TypeError text for `x.prop` when x is null / undefined.
pub fn read_err(of_null: bool, prop: &str) -> String {
    format!("Cannot read properties of {} (reading '{prop}')", if of_null { "null" } else { "undefined" })
}

/// `app.openalgoSecurity?.locked`. STAGE10-TODO(security): read `mods::security::locked()` once that module is integrated
/// (the app lock was removed in 2.0.49, so it is false in practice); until then the sidecar answers.
pub async fn locked(ctx: &Ctx) -> bool {
    if ctx.app.is_none() {
        return false;
    }
    super::sidecar_state::security_locked(ctx).await
}

/// Same for synchronous handlers (`sendSync`): asks on a helper thread so the caller's runtime is not blocked inside itself.
pub fn locked_blocking(ctx: &std::sync::Arc<Ctx>) -> bool {
    if ctx.app.is_none() {
        return false;
    }
    let c = ctx.clone();
    std::thread::spawn(move || tauri::async_runtime::block_on(async move { super::sidecar_state::security_locked(&c).await }))
        .join()
        .unwrap_or(false)
}

/// `app.getPath('documents')`.
pub fn documents(ctx: &Ctx) -> String {
    if let Some(p) = std::env::var_os("PENNY_PATH_DOCUMENTS").filter(|s| !s.is_empty()) {
        return PathBuf::from(p).to_string_lossy().into_owned();
    }
    if let Some(app) = &ctx.app {
        use tauri::Manager as _;
        if let Ok(p) = app.path().document_dir() {
            return p.to_string_lossy().into_owned();
        }
    }
    let home = std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_default();
    home.join("Documents").to_string_lossy().into_owned()
}

/// `process.resourcesPath` as the sidecar sets it (install-language.json lives there).
pub fn resources_path() -> PathBuf {
    match std::env::var_os("PENNY_RESOURCES_PATH").filter(|s| !s.is_empty()) {
        Some(p) => PathBuf::from(p),
        None => crate::host::app_root().join("rust-host").join("resources"),
    }
}

fn harness_answer() -> Option<String> {
    std::env::var("PENNY_TEST_DIALOG_PATH").ok().filter(|s| !s.is_empty())
}

pub enum Kind {
    Save,
    OpenFile,
    OpenFolder,
}

pub struct Dialog<'a> {
    pub kind: Kind,
    pub title: String,
    /// Electron `defaultPath`: a folder, or a full file path for a save dialog.
    pub default_path: Option<String>,
    pub filter: Option<(String, &'a [&'a str])>,
}

fn builder(app: &tauri::AppHandle, win: Option<u64>, d: &Dialog) -> tauri_plugin_dialog::FileDialogBuilder<tauri::Wry> {
    use tauri::Manager as _;
    use tauri_plugin_dialog::DialogExt as _;
    let mut b = app.dialog().file().set_title(&d.title);
    if let Some(w) = win.and_then(|w| app.get_webview_window(&crate::wins::label(w))) {
        b = b.set_parent(&w);
    }
    if let Some((name, exts)) = &d.filter {
        b = b.add_filter(name, exts);
    }
    if let Some(dp) = d.default_path.as_deref().filter(|s| !s.is_empty()) {
        let p = PathBuf::from(dp);
        if matches!(d.kind, Kind::Save) && !p.is_dir() {
            if let Some(parent) = p.parent().filter(|x| !x.as_os_str().is_empty()) {
                b = b.set_directory(parent);
            }
            if let Some(n) = p.file_name() {
                b = b.set_file_name(n.to_string_lossy());
            }
        } else {
            b = b.set_directory(&p);
        }
    }
    if matches!(d.kind, Kind::OpenFolder) {
        b = b.set_can_create_directories(true);
    }
    b
}

/// Shows the dialog parented to window `win`; Some(path) or None when canceled.
pub async fn show(ctx: &Ctx, win: u64, d: Dialog<'_>) -> Option<String> {
    let Some(app) = &ctx.app else { return harness_answer() };
    let (tx, rx) = tokio::sync::oneshot::channel();
    let to_s = |f: Option<tauri_plugin_dialog::FilePath>| f.and_then(|f| f.into_path().ok()).map(|p| p.to_string_lossy().into_owned());
    let b = builder(app, Some(win), &d);
    match d.kind {
        Kind::Save => b.save_file(move |f| {
            let _ = tx.send(to_s(f));
        }),
        Kind::OpenFile => b.pick_file(move |f| {
            let _ = tx.send(to_s(f));
        }),
        Kind::OpenFolder => b.pick_folder(move |f| {
            let _ = tx.send(to_s(f));
        }),
    }
    rx.await.ok().flatten()
}

/// `dialog.showOpenDialogSync` without a parent (first-run folder pick, before any window exists).
pub fn show_blocking(app: Option<&tauri::AppHandle>, d: Dialog<'_>) -> Option<String> {
    let Some(app) = app else { return harness_answer() };
    let b = builder(app, None, &d);
    let r = match d.kind {
        Kind::Save => b.blocking_save_file(),
        Kind::OpenFile => b.blocking_pick_file(),
        Kind::OpenFolder => b.blocking_pick_folder(),
    };
    r.and_then(|f| f.into_path().ok()).map(|p| p.to_string_lossy().into_owned())
}

/// Node `path.basename` / `path.dirname` for Windows paths.
pub fn basename(p: &str) -> String {
    let t = p.trim_end_matches(['\\', '/']);
    t.rsplit(['\\', '/']).next().unwrap_or("").to_string()
}
pub fn dirname(p: &str) -> String {
    std::path::Path::new(p).parent().map(|x| x.to_string_lossy().into_owned()).filter(|s| !s.is_empty()).unwrap_or_else(|| ".".into())
}

/// `.length` of a JS string.
pub fn len16(s: &str) -> usize {
    crate::jsutil::len16(s)
}
