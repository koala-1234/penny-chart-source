//! What a page gets from Electron without asking and WebView2 / Tauri does differently:
//! - `confirm()` / `alert()`: tauri-plugin-dialog replaces them in every page by async functions (always truthy, so every
//!   `if(!confirm(..))return` went on and deleted without a question). `keep_native_dialogs()` must be registered BEFORE that
//!   plugin: it ignores the plugin's assignment. The dialogs themselves are native message boxes titled "Penny Chart"
//!   (`ScriptDialogOpening`), not WebView2's "tauri.localhost says".
//! - a download (CSV, .pnix ...) asks where to save, as Electron does; WebView2 writes to the Downloads folder.
//! - clipboard reading and notifications are granted to the app's own pages, as Electron grants them.
//! - F5, Ctrl+P, Ctrl+F, F12 ... are not browser commands (the pages still get the keys).
//! - `webUtils.getPathForFile`: the page posts the File object, the host reads its path (`__win:file-path`).
use crate::ipc::Router;
use std::collections::HashMap;
use std::sync::{Condvar, Mutex, OnceLock};

/// The first assignment after this script is the dialog plugin's; later ones (a test's stub) count.
const KEEP_JS: &str = "(function(){['confirm','alert'].forEach(function(k){var f=window[k],n=0;Object.defineProperty(window,k,{configurable:true,enumerable:true,get:function(){return f;},set:function(v){if(n++)f=v;}});});})();";

pub fn keep_native_dialogs() -> tauri::plugin::TauriPlugin<tauri::Wry> {
    tauri::plugin::Builder::new("penny-native-dialogs").js_init_script(KEEP_JS.to_string()).build()
}

type Paths = (Mutex<HashMap<(u64, String), String>>, Condvar);
fn paths() -> &'static Paths {
    static P: OnceLock<Paths> = OnceLock::new();
    P.get_or_init(Default::default)
}

pub fn register(r: &mut Router, _ctx: &std::sync::Arc<crate::ipc::Ctx>) {
    // localStorage of the Electron edition (profile_import.rs): the first page takes it, then says so
    r.on_sync("__win:page-storage", |c| {
        let f = c.ctx.user_data.join(crate::profile_import::PAGE_STORAGE);
        Ok(std::fs::read_to_string(f).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(serde_json::Value::Null))
    });
    r.on_sync("__win:page-storage-done", |c| {
        let f = c.ctx.user_data.join(crate::profile_import::PAGE_STORAGE);
        let _ = std::fs::rename(&f, f.with_extension("json.done"));
        crate::host::log(&format!("page storage of the old version: {} keys taken", crate::jsutil::js_string(&super::win_common::arg(&c, 0).unwrap_or_default())));
        Ok(crate::ipc::undef())
    });
    // [id] -> the path of the file posted as `{pennyFile:id}` just before ('' when it has none)
    r.on_sync("__win:file-path", |c| {
        let key = (c.win, crate::jsutil::js_string(&super::win_common::arg(&c, 0).unwrap_or_default()));
        let (m, cv) = paths();
        let g = m.lock().unwrap_or_else(|e| e.into_inner());
        let (mut g, _) = cv.wait_timeout_while(g, std::time::Duration::from_secs(2), |g| !g.contains_key(&key)).unwrap_or_else(|e| e.into_inner());
        Ok(serde_json::Value::String(g.remove(&key).unwrap_or_default()))
    });
}

#[cfg(windows)]
pub use win::attach;

#[cfg(windows)]
mod win {
    use super::paths;
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use tauri_plugin_dialog::{DialogExt, MessageDialogButtons};
    use webview2_com::Microsoft::Web::WebView2::Win32::*;
    use webview2_com::{take_pwstr, DownloadStartingEventHandler, ScriptDialogOpeningEventHandler, SetPermissionStateCompletedHandler, WebMessageReceivedEventHandler};
    use windows62::core::{Interface, HSTRING, PCWSTR, PWSTR};

    thread_local! {
        // UI thread only: COM objects are not Send, and the answer comes from the dialog's own thread
        static DIALOGS: RefCell<HashMap<u64, (ICoreWebView2ScriptDialogOpeningEventArgs, ICoreWebView2Deferral)>> = RefCell::new(HashMap::new());
        static DOWNLOADS: RefCell<HashMap<u64, (ICoreWebView2DownloadStartingEventArgs, ICoreWebView2Deferral)>> = RefCell::new(HashMap::new());
    }
    static NEXT: AtomicU64 = AtomicU64::new(1);

    unsafe fn text(f: impl FnOnce(&mut PWSTR) -> windows62::core::Result<()>) -> String {
        let mut p = PWSTR::null();
        if f(&mut p).is_ok() { take_pwstr(p) } else { String::new() }
    }

    /// Called on the UI thread for every window (wins::close_with_page).
    pub unsafe fn attach(w: &tauri::WebviewWindow, wv: &ICoreWebView2) {
        let mut tok = 0i64;
        if let Ok(s) = wv.Settings() {
            if let Ok(s3) = s.cast::<ICoreWebView2Settings3>() {
                let _ = s3.SetAreBrowserAcceleratorKeysEnabled(false);
            }
            let w = w.clone();
            let on = wv.add_ScriptDialogOpening(&ScriptDialogOpeningEventHandler::create(Box::new(move |_, args| script_dialog(&w, args))), &mut tok);
            if on.is_ok() {
                let _ = s.SetAreDefaultScriptDialogsEnabled(false);
            }
        }
        if let Ok(wv4) = wv.cast::<ICoreWebView2_4>() {
            let w = w.clone();
            let _ = wv4.add_DownloadStarting(&DownloadStartingEventHandler::create(Box::new(move |_, args| download(&w, args))), &mut tok);
        }
        let id = crate::wins::win_id(w.label());
        let _ = wv.add_WebMessageReceived(
            &WebMessageReceivedEventHandler::create(Box::new(move |_, args| {
                let Some(a) = args else { return Ok(()) };
                let msg = text(|p| a.TryGetWebMessageAsString(p));
                let Some(key) = msg.strip_prefix("pennyFile:").map(str::to_string) else { return Ok(()) };
                let path = a
                    .cast::<ICoreWebView2WebMessageReceivedEventArgs2>()
                    .and_then(|a| a.AdditionalObjects())
                    .and_then(|o| o.GetValueAtIndex(0))
                    .and_then(|o| o.cast::<ICoreWebView2File>())
                    .map(|f| text(|p| f.Path(p)))
                    .unwrap_or_default();
                let (m, cv) = paths();
                let mut g = m.lock().unwrap_or_else(|e| e.into_inner());
                if g.len() > 50 {
                    g.clear(); // answers nobody asked for
                }
                g.insert((id, key), path);
                cv.notify_all();
                Ok(())
            })),
            &mut tok,
        );
        static GRANT: std::sync::Once = std::sync::Once::new();
        GRANT.call_once(|| {
            let Ok(p) = wv.cast::<ICoreWebView2_13>().and_then(|v| v.Profile()).and_then(|p| p.cast::<ICoreWebView2Profile4>()) else { return };
            let origin = HSTRING::from("http://tauri.localhost");
            for k in [COREWEBVIEW2_PERMISSION_KIND_CLIPBOARD_READ, COREWEBVIEW2_PERMISSION_KIND_NOTIFICATIONS] {
                let _ = p.SetPermissionState(k, PCWSTR(origin.as_ptr()), COREWEBVIEW2_PERMISSION_STATE_ALLOW, &SetPermissionStateCompletedHandler::create(Box::new(|_| Ok(()))));
            }
        });
    }

    unsafe fn script_dialog(w: &tauri::WebviewWindow, args: Option<ICoreWebView2ScriptDialogOpeningEventArgs>) -> windows62::core::Result<()> {
        let Some(a) = args else { return Ok(()) };
        let mut kind = COREWEBVIEW2_SCRIPT_DIALOG_KIND::default();
        a.Kind(&mut kind)?;
        if kind == COREWEBVIEW2_SCRIPT_DIALOG_KIND_BEFOREUNLOAD {
            return a.Accept(); // no page uses it
        }
        let msg = text(|p| a.Message(p));
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        let d = a.GetDeferral()?;
        DIALOGS.with(|m| m.borrow_mut().insert(n, (a.clone(), d)));
        let buttons = if kind == COREWEBVIEW2_SCRIPT_DIALOG_KIND_ALERT { MessageDialogButtons::Ok } else { MessageDialogButtons::OkCancel };
        let w2 = w.clone();
        w.dialog().message(msg).title("Penny Chart").buttons(buttons).parent(w).show(move |yes| {
            let _ = w2.run_on_main_thread(move || {
                if let Some((a, d)) = DIALOGS.with(|m| m.borrow_mut().remove(&n)) {
                    if yes {
                        let _ = a.Accept();
                    }
                    let _ = d.Complete();
                }
            });
        });
        Ok(())
    }

    unsafe fn download(w: &tauri::WebviewWindow, args: Option<ICoreWebView2DownloadStartingEventArgs>) -> windows62::core::Result<()> {
        let Some(a) = args else { return Ok(()) };
        if crate::mods::dev_control::downloads_taken() {
            return Ok(());
        }
        let _ = a.SetHandled(true); // no download bubble over the page
        let file = PathBuf::from(text(|p| a.ResultFilePath(p)));
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        let d = a.GetDeferral()?;
        DOWNLOADS.with(|m| m.borrow_mut().insert(n, (a.clone(), d)));
        let mut b = w.dialog().file().set_parent(w);
        if let Some(name) = file.file_name() {
            b = b.set_file_name(name.to_string_lossy());
        }
        if let Some(dir) = file.parent().filter(|d| d.is_dir()) {
            b = b.set_directory(dir);
        }
        if let Some(ext) = Path::new(&file).extension().and_then(|e| e.to_str()) {
            b = b.add_filter(format!("{} (*.{ext})", ext.to_uppercase()), &[ext]);
        }
        let w2 = w.clone();
        b.save_file(move |to| {
            let to = to.and_then(|p| p.into_path().ok());
            let _ = w2.run_on_main_thread(move || {
                if let Some((a, d)) = DOWNLOADS.with(|m| m.borrow_mut().remove(&n)) {
                    let _ = match to {
                        Some(p) => a.SetResultFilePath(PCWSTR(HSTRING::from(p.as_os_str()).as_ptr())),
                        None => a.SetCancel(true),
                    };
                    let _ = d.Complete();
                }
            });
        });
        Ok(())
    }
}
