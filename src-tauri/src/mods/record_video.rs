//! Port of `record-video.cjs`: saving screen recordings (`record:save` open/chunk/close or whole), the recordings folder
//! (`record:folder`, `record:folder-get`, `record:folder-choose`, `record:folder-reset`, `<userData>/record-folder.json`)
//! and `record:reveal`. Same file names (`Penny-<name>-<YYYYMMDD-HHMMSS>.webm|mp4`, `.part` while recording), same results.
//! Not ported: `session.setDisplayMediaRequestHandler` (Electron picks the page's own frame for getDisplayMedia). Here the
//! browser flag `--auto-accept-this-tab-capture` (host.rs) with `preferCurrentTab` gives the page itself, without a picker.
//! Differences: OS error texts are Rust's. Default folder = the Videos known folder (Tauri path API, like Electron's
//! getPath('videos')). Headless harness: `PENNY_PATH_VIDEOS` replaces the Videos folder and `PENNY_TEST_PICK_FOLDER`
//! answers the folder dialog (unset/empty = canceled); shell actions are no-ops there.
use super::ext_common::{media_dir, node_is_absolute, node_join, node_resolve, null_read, open_path, parse_file, safe_file_name, show_item_in_folder, stamp, stringify, truthy};
use super::main_locale::l;
use crate::ipc::{err, get_bytes, is_undef, Call, Ctx, Router};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

fn config(ctx: &Ctx) -> String {
    node_join(&[&ctx.user_data.to_string_lossy(), "record-folder.json"])
}
pub fn fallback(ctx: &Ctx) -> String {
    node_join(&[&media_dir(ctx, "videos").to_string_lossy(), "Penny Chart"])
}
/// The recordings folder: the saved choice if it is still an absolute existing folder, else Videos\Penny Chart.
pub fn folder(ctx: &Ctx) -> String {
    if let Ok(v) = parse_file(std::path::Path::new(&config(ctx))) {
        if let Some(p) = v.get("folder").and_then(|f| f.as_str()) {
            if node_is_absolute(p) && std::fs::metadata(p).is_ok_and(|m| m.is_dir()) {
                return p.to_string();
            }
        }
    }
    fallback(ctx)
}

/// First argument as the JS default parameter sees it: None = undefined (-> `{}`), Some(Null) = null.
fn first(c: &Call) -> Option<Value> {
    c.args.first().filter(|v| !is_undef(v)).cloned()
}
fn field<'a>(p: &'a Value, k: &str) -> Option<&'a Value> {
    p.as_object().and_then(|o| o.get(k)).filter(|v| !is_undef(v))
}

/// `Buffer.from(x)` for what the page sends (Uint8Array, number array or string).
fn to_bytes(v: Option<&Value>) -> Vec<u8> {
    match v {
        Some(Value::String(s)) => s.as_bytes().to_vec(),
        Some(Value::Array(a)) => a.iter().map(|x| x.as_f64().filter(|f| f.is_finite()).map(|f| (f.trunc() as i64 & 255) as u8).unwrap_or(0)).collect(),
        Some(x) => get_bytes(x).unwrap_or_default(),
        None => vec![],
    }
}
/// `p.bytes?.length` truthy
fn has_len(v: Option<&Value>) -> bool {
    match v {
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(x) => get_bytes(x).is_some_and(|b| !b.is_empty()),
        None => false,
    }
}

fn new_file(ctx: &Ctx, p: &Value) -> Result<String, String> {
    let dir = folder(ctx);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let ext = if field(p, "ext").and_then(|e| e.as_str()) == Some("mp4") { ".mp4" } else { ".webm" };
    Ok(node_join(&[&dir, &format!("Penny-{}-{}{}", safe_file_name(field(p, "name")), stamp(), ext)]))
}

#[derive(Default)]
pub struct Rec {
    open: HashMap<String, String>,
    seq: u64,
}

pub fn save(ctx: &Ctx, st: &Mutex<Rec>, p: &Value) -> Result<Value, String> {
    let stage = field(p, "stage").and_then(|s| s.as_str());
    if stage == Some("open") {
        let file = new_file(ctx, p)?;
        let id = {
            let mut g = st.lock().unwrap();
            g.seq += 1;
            g.seq.to_string()
        };
        std::fs::write(format!("{file}.part"), b"").map_err(|e| e.to_string())?;
        st.lock().unwrap().open.insert(id.clone(), file.clone());
        return Ok(json!({"ok": true, "id": id, "file": file}));
    }
    if stage == Some("chunk") || stage == Some("close") {
        let id = super::ext_common::js_str(field(p, "id"));
        let Some(file) = st.lock().unwrap().open.get(&id).cloned() else { return Err(l("en103.main.rec.noFile")) };
        let part = format!("{file}.part");
        if has_len(field(p, "bytes")) {
            use std::io::Write as _;
            let mut f = std::fs::OpenOptions::new().append(true).create(true).open(&part).map_err(|e| e.to_string())?;
            f.write_all(&to_bytes(field(p, "bytes"))).map_err(|e| e.to_string())?;
        }
        if stage == Some("chunk") {
            return Ok(json!({"ok": true}));
        }
        st.lock().unwrap().open.remove(&id);
        if std::fs::metadata(&part).map_err(|e| e.to_string())?.len() == 0 {
            let _ = std::fs::remove_file(&part);
            return Err(l("en103.main.rec.empty"));
        }
        std::fs::rename(&part, &file).map_err(|e| e.to_string())?;
        return Ok(json!({"ok": true, "file": file}));
    }
    let bytes = if truthy(field(p, "bytes")) { to_bytes(field(p, "bytes")) } else { vec![] };
    if bytes.is_empty() {
        return Err(l("en103.main.rec.empty"));
    }
    let file = new_file(ctx, p)?;
    std::fs::write(&file, bytes).map_err(|e| e.to_string())?;
    Ok(json!({"ok": true, "file": file}))
}

/// Folder dialog: Some(path) or None (canceled). Parent = the asking window.
async fn pick_folder(ctx: &Ctx, win: u64, default: &str) -> Option<String> {
    let Some(app) = &ctx.app else {
        return std::env::var("PENNY_TEST_PICK_FOLDER").ok().filter(|s| !s.is_empty());
    };
    use tauri::Manager as _;
    use tauri_plugin_dialog::DialogExt as _;
    let (tx, rx) = tokio::sync::oneshot::channel();
    let mut b = app.dialog().file().set_title(l("en103.main.rec.folderTitle")).set_directory(default);
    if let Some(w) = app.get_webview_window(&crate::wins::label(win)) {
        b = b.set_parent(&w);
    }
    b.pick_folder(move |f| {
        let _ = tx.send(f.and_then(|f| f.into_path().ok()).map(|p| p.to_string_lossy().into_owned()));
    });
    rx.await.ok().flatten()
}

/// `fs.mkdirSync(dir, {recursive: true})` with Node's error text. A dangling link on the way (a moved Videos folder)
/// makes Rust report "already exists" (os error 183); Node reports ENOENT there.
fn mkdir_p(dir: &str) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| {
        use std::io::ErrorKind as K;
        let head = match e.kind() {
            K::NotFound => "ENOENT: no such file or directory".to_string(),
            K::AlreadyExists if !std::path::Path::new(dir).is_dir() => "ENOENT: no such file or directory".to_string(),
            K::PermissionDenied => "EPERM: operation not permitted".to_string(),
            _ => e.to_string(),
        };
        format!("{head}, mkdir '{dir}'")
    })
}

pub fn register(r: &mut Router, _ctx: &Arc<Ctx>) {
    let st = Arc::new(Mutex::new(Rec::default()));
    let s2 = st.clone();
    r.handle("record:save", move |c| {
        let st = s2.clone();
        async move {
            let p = first(&c).unwrap_or_else(|| json!({}));
            let res = if p.is_null() { Err(null_read("stage")) } else { save(&c.ctx, &st, &p) };
            Ok(match res {
                Ok(v) => v,
                Err(e) => json!({"ok": false, "error": e}),
            })
        }
    });
    r.handle("record:reveal", |c| async move {
        let p = first(&c).unwrap_or_else(|| json!({}));
        if p.is_null() {
            return Err(err(null_read("file")));
        }
        let f = field(&p, "file");
        let file = node_resolve(&if truthy(f) { super::ext_common::js_str(f) } else { String::new() });
        if std::path::Path::new(&file).exists() {
            show_item_in_folder(&c.ctx, &file);
        } else {
            let dir = folder(&c.ctx);
            mkdir_p(&dir).map_err(err)?;
            open_path(&c.ctx, &dir);
        }
        Ok(json!({"ok": true}))
    });
    r.handle("record:folder", |c| async move {
        let dir = folder(&c.ctx);
        mkdir_p(&dir).map_err(err)?;
        open_path(&c.ctx, &dir);
        Ok(json!({"ok": true, "data": {"path": folder(&c.ctx)}}))
    });
    r.handle("record:folder-get", |c| async move {
        let f = folder(&c.ctx);
        let d = f == fallback(&c.ctx);
        Ok(json!({"ok": true, "data": {"path": f, "isDefault": d}}))
    });
    r.handle("record:folder-choose", |c| async move {
        let res: Result<Value, String> = async {
            let Some(dir) = pick_folder(&c.ctx, c.win, &folder(&c.ctx)).await else {
                return Ok(json!({"canceled": true, "path": folder(&c.ctx)}));
            };
            if !node_is_absolute(&dir) || !std::fs::metadata(&dir).map_err(|e| e.to_string())?.is_dir() {
                return Err(l("en103.main.rec.folderCheck"));
            }
            std::fs::write(config(&c.ctx), stringify(&json!({"folder": dir}), 2)).map_err(|e| e.to_string())?;
            Ok(json!({"path": dir}))
        }
        .await;
        Ok(match res {
            Ok(data) => json!({"ok": true, "data": data}),
            Err(m) => json!({"ok": false, "error": {"message": m}}),
        })
    });
    r.handle("record:folder-reset", |c| async move {
        let _ = std::fs::remove_file(config(&c.ctx));
        Ok(json!({"ok": true, "data": {"path": folder(&c.ctx)}}))
    });
}
