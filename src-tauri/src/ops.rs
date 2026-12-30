// `call` ops from the sidecar (STAGE0-PROTOCOL.md "call ops"). Every Ok value is a codec-encoded string.
use crate::host::{log, Host};
use crate::wins::{err, R};
use base64::Engine as _;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tauri::Manager;
use tauri_plugin_clipboard_manager::ClipboardExt;
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind, MessageDialogResult};
use tauri_plugin_opener::OpenerExt;

const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;

fn enc(v: Value) -> Value {
    Value::String(v.to_string())
}

fn s<'a>(a: &'a Value, k: &str) -> Option<&'a str> {
    a.get(k).and_then(|v| v.as_str())
}

fn unsupported(op: &str) -> Value {
    json!({"message": format!("unsupported op {op}"), "code":"unsupported"})
}

pub async fn dispatch(h: &Arc<Host>, op: &str, a: Value) -> R {
    if op.starts_with("win.") {
        return crate::wins::op(h, op, a).await;
    }
    match op {
        // stage 10: sidecar JS calling a channel that Rust owns now ({ch, win?, args: encoded array string})
        "rust.invoke" => {
            let ch = s(&a, "ch").unwrap_or("");
            let win = a.get("win").and_then(|v| v.as_u64()).unwrap_or(0);
            let args = s(&a, "args").unwrap_or("[]");
            match h.router.invoke(&h.ctx, win, ch, args).await {
                Some(Ok(v)) => Ok(Value::String(v)),
                Some(Err(e)) => Err(e),
                None => Err(json!({"message": format!("no rust handler for {ch}"), "code": "ENOHANDLER"})),
            }
        }
        "rust.channels" => Ok(enc(json!(h.router.channels()))),
        "dialog.open" | "dialog.save" | "dialog.message" => {
            let h2 = h.clone();
            let op2 = op.to_string();
            tauri::async_runtime::spawn_blocking(move || dialog(&h2, &op2, &a))
                .await
                .map_err(|e| err(e.to_string()))?
        }
        "shell.openExternal" => {
            let url = s(&a, "url").ok_or_else(|| err("missing url"))?;
            h.app.opener().open_url(url, None::<&str>).map_err(|e| err(e.to_string()))?;
            Ok(enc(Value::Null))
        }
        "shell.openPath" => {
            let p = s(&a, "path").unwrap_or("");
            // Electron returns "" on success or an error text
            let r = match h.app.opener().open_path(p, None::<&str>) {
                Ok(()) => String::new(),
                Err(e) => e.to_string(),
            };
            Ok(enc(json!(r)))
        }
        "shell.showItemInFolder" => {
            let p = s(&a, "path").unwrap_or("");
            if let Err(e) = h.app.opener().reveal_item_in_dir(p) {
                log(&format!("showItemInFolder: {e}"));
            }
            Ok(enc(Value::Null))
        }
        "clipboard.readText" => Ok(enc(json!(h.app.clipboard().read_text().unwrap_or_default()))),
        "clipboard.writeText" => {
            h.app.clipboard().write_text(s(&a, "text").unwrap_or("").to_string()).map_err(|e| err(e.to_string()))?;
            Ok(enc(Value::Null))
        }
        "clipboard.readImage" => {
            let png = match h.app.clipboard().read_image() {
                Ok(img) => encode_png(img.rgba(), img.width(), img.height()).unwrap_or_default(),
                Err(_) => Vec::new(),
            };
            Ok(enc(json!({"$u": B64.encode(png)})))
        }
        "clipboard.writeImage" => {
            let bytes = B64.decode(s(&a, "png").unwrap_or("")).map_err(|e| err(format!("bad base64: {e}")))?;
            let (rgba, w, hgt) = decode_png(&bytes).map_err(err)?;
            let img = tauri::image::Image::new_owned(rgba, w, hgt);
            h.app.clipboard().write_image(&img).map_err(|e| err(e.to_string()))?;
            Ok(enc(Value::Null))
        }
        "screen.all" => Ok(enc(screens(h))),
        "screen.cursor" => {
            let p = h.app.cursor_position().map_err(|e| err(e.to_string()))?;
            let sf = h
                .app
                .monitor_from_point(p.x, p.y)
                .ok()
                .flatten()
                .map(|m| m.scale_factor())
                .unwrap_or(1.0);
            Ok(enc(json!({"x": (p.x / sf).round(), "y": (p.y / sf).round()})))
        }
        #[cfg(windows)]
        "dpapi.protect" | "dpapi.unprotect" => {
            let data = B64.decode(s(&a, "b64").unwrap_or("")).map_err(|e| err(format!("bad base64: {e}")))?;
            let out = if op == "dpapi.protect" { crate::win32::protect(&data) } else { crate::win32::unprotect(&data) }.map_err(err)?;
            Ok(enc(json!(B64.encode(out))))
        }
        "app.quit" | "app.exit" | "app.relaunch" => Ok(enc(Value::Null)), // acted on in after_reply
        "app.focus" => {
            let mut ws: Vec<_> = h.app.webview_windows().into_values().filter(|w| w.is_visible().unwrap_or(false)).collect();
            ws.sort_by_key(|w| w.label().to_string());
            if let Some(w) = ws.first() {
                let _ = w.unminimize();
                let _ = w.set_focus();
            }
            Ok(enc(Value::Null))
        }
        #[cfg(windows)]
        "app.userModelId" => {
            if let Some(id) = s(&a, "id") {
                crate::win32::set_user_model_id(id).map_err(err)?;
            }
            Ok(enc(Value::Null))
        }
        "app.exe" => Ok(enc(json!(std::env::current_exe().map(|p| p.to_string_lossy().to_string()).unwrap_or_default()))),
        #[cfg(windows)]
        "app.idleTime" => Ok(enc(json!(crate::win32::idle_seconds()))),
        _ => Err(unsupported(op)),
    }
}

/// Things that must happen after the reply went out.
pub async fn after_reply(h: &Arc<Host>, op: &str) {
    match op {
        "app.quit" => {
            // the sidecar emits before-quit/will-quit and exits; the exit watcher then ends the host
            h.shutdown();
            tokio::time::sleep(Duration::from_secs(10)).await;
            log("sidecar did not exit 10 s after quit; exiting");
            h.app.exit(0);
        }
        "app.exit" => {
            h.quitting.store(true, std::sync::atomic::Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(50)).await;
            h.app.exit(0);
        }
        "app.relaunch" => {
            // Electron: relaunch happens when the app later quits. Here: start a new host right away
            // (single-instance would refuse it while we run), so defer to process exit instead.
            RELAUNCH.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        _ => {}
    }
}

pub static RELAUNCH: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn screens(h: &Host) -> Value {
    let primary = h.app.primary_monitor().ok().flatten().map(|m| (m.position().x, m.position().y));
    let mons = h.app.available_monitors().unwrap_or_default();
    let list: Vec<Value> = mons
        .iter()
        .map(|m| {
            let sf = m.scale_factor();
            let (p, sz) = (m.position(), m.size());
            let wa = m.work_area();
            let l = |v: f64| (v / sf).round();
            let name = m.name().cloned().unwrap_or_default();
            // stable numeric id from the device name (FNV-1a)
            let id = name.bytes().fold(0x811c9dc5u32, |acc, b| (acc ^ b as u32).wrapping_mul(0x01000193));
            json!({
                "id": id,
                "label": name,
                "bounds": {"x": l(p.x as f64), "y": l(p.y as f64), "width": l(sz.width as f64), "height": l(sz.height as f64)},
                "workArea": {"x": l(wa.position.x as f64), "y": l(wa.position.y as f64), "width": l(wa.size.width as f64), "height": l(wa.size.height as f64)},
                "scaleFactor": sf,
                "primary": primary == Some((p.x, p.y)),
            })
        })
        .collect();
    Value::Array(list)
}

fn encode_png(rgba: &[u8], w: u32, h: u32) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    {
        let mut e = png::Encoder::new(&mut out, w, h);
        e.set_color(png::ColorType::Rgba);
        e.set_depth(png::BitDepth::Eight);
        let mut wr = e.write_header().map_err(|x| x.to_string())?;
        wr.write_image_data(rgba).map_err(|x| x.to_string())?;
    }
    Ok(out)
}

fn decode_png(bytes: &[u8]) -> Result<(Vec<u8>, u32, u32), String> {
    let mut d = png::Decoder::new(std::io::Cursor::new(bytes));
    d.set_transformations(png::Transformations::normalize_to_color8() | png::Transformations::ALPHA);
    let mut r = d.read_info().map_err(|x| x.to_string())?;
    let mut buf = vec![0; r.output_buffer_size()];
    let info = r.next_frame(&mut buf).map_err(|x| x.to_string())?;
    buf.truncate(info.buffer_size());
    let (w, h) = (info.width, info.height);
    let rgba = match info.color_type {
        png::ColorType::Rgba => buf,
        png::ColorType::GrayscaleAlpha => buf.chunks(2).flat_map(|c| [c[0], c[0], c[0], c[1]]).collect(),
        png::ColorType::Rgb => buf.chunks(3).flat_map(|c| [c[0], c[1], c[2], 255]).collect(),
        png::ColorType::Grayscale => buf.iter().flat_map(|&g| [g, g, g, 255]).collect(),
        png::ColorType::Indexed => return Err("indexed png not expanded".into()),
    };
    Ok((rgba, w, h))
}

fn dialog(h: &Arc<Host>, op: &str, a: &Value) -> R {
    let parent = a.get("win").and_then(|v| v.as_u64()).and_then(|id| h.app.get_webview_window(&crate::wins::label(id)));
    if op == "dialog.message" {
        let message = s(a, "message").unwrap_or("");
        let text = match s(a, "detail") {
            Some(d) if !d.is_empty() => format!("{message}\n\n{d}"),
            _ => message.to_string(),
        };
        let kind = match s(a, "type").unwrap_or("none") {
            "error" => MessageDialogKind::Error,
            "warning" | "question" => MessageDialogKind::Warning,
            _ => MessageDialogKind::Info,
        };
        let buttons: Vec<String> = a
            .get("buttons")
            .and_then(|v| v.as_array())
            .map(|v| v.iter().filter_map(|b| b.as_str().map(String::from)).collect())
            .unwrap_or_default();
        // The plugin (rfd) offers at most 3 custom buttons. With more than 3, only the first 3 are shown
        // (a stage-0 fallback; a TaskDialogIndirect version can replace it later).
        if buttons.len() > 3 {
            log(&format!("dialog.message: {} buttons, showing the first 3", buttons.len()));
        }
        let kinds = match buttons.len() {
            0 => MessageDialogButtons::Ok,
            1 => MessageDialogButtons::OkCustom(buttons[0].clone()),
            2 => MessageDialogButtons::OkCancelCustom(buttons[0].clone(), buttons[1].clone()),
            _ => MessageDialogButtons::YesNoCancelCustom(buttons[0].clone(), buttons[1].clone(), buttons[2].clone()),
        };
        let mut d = h.app.dialog().message(text).kind(kind).buttons(kinds);
        if let Some(t) = s(a, "title") {
            d = d.title(t);
        }
        if let Some(p) = &parent {
            d = d.parent(p);
        }
        let n = buttons.len().max(1);
        let cancel = a.get("cancelId").and_then(|v| v.as_u64()).map(|v| v as usize).unwrap_or(if n > 1 { n.min(3) - 1 } else { 0 });
        let response = match d.blocking_show_with_result() {
            MessageDialogResult::Custom(label) => buttons.iter().position(|b| *b == label).unwrap_or(cancel),
            MessageDialogResult::Ok | MessageDialogResult::Yes => 0,
            MessageDialogResult::No => 1,
            MessageDialogResult::Cancel => {
                if buttons.len() >= 3 {
                    2
                } else {
                    cancel
                }
            }
        };
        // checkboxLabel is not supported by the native box in stage 0: checkboxChecked is always false
        return Ok(enc(json!({"response": response, "checkboxChecked": false})));
    }
    let mut f = h.app.dialog().file();
    if let Some(t) = s(a, "title") {
        f = f.set_title(t);
    }
    if let Some(p) = &parent {
        f = f.set_parent(p);
    }
    if let Some(filters) = a.get("filters").and_then(|v| v.as_array()) {
        for flt in filters {
            let name = s(flt, "name").unwrap_or("");
            let exts: Vec<String> = flt
                .get("extensions")
                .and_then(|v| v.as_array())
                .map(|v| v.iter().filter_map(|x| x.as_str().map(String::from)).collect())
                .unwrap_or_default();
            let refs: Vec<&str> = exts.iter().map(|x| x.as_str()).collect();
            f = f.add_filter(name, &refs);
        }
    }
    if let Some(dp) = s(a, "defaultPath").filter(|x| !x.is_empty()) {
        let p = PathBuf::from(dp);
        if p.is_dir() {
            f = f.set_directory(&p);
        } else {
            if let Some(parent) = p.parent().filter(|x| !x.as_os_str().is_empty()) {
                f = f.set_directory(parent);
            }
            if let Some(n) = p.file_name() {
                f = f.set_file_name(n.to_string_lossy());
            }
        }
    }
    let to_s = |fp: tauri_plugin_dialog::FilePath| fp.into_path().map(|p| p.to_string_lossy().to_string()).unwrap_or_default();
    if op == "dialog.save" {
        return Ok(enc(match f.blocking_save_file() {
            Some(p) => json!({"canceled": false, "filePath": to_s(p)}),
            None => json!({"canceled": true, "filePath": ""}),
        }));
    }
    let props: Vec<&str> = a
        .get("properties")
        .and_then(|v| v.as_array())
        .map(|v| v.iter().filter_map(|x| x.as_str()).collect())
        .unwrap_or_default();
    let dir = props.contains(&"openDirectory");
    let multi = props.contains(&"multiSelections");
    let picked: Option<Vec<tauri_plugin_dialog::FilePath>> = match (dir, multi) {
        (true, true) => f.blocking_pick_folders(),
        (true, false) => f.blocking_pick_folder().map(|p| vec![p]),
        (false, true) => f.blocking_pick_files(),
        (false, false) => f.blocking_pick_file().map(|p| vec![p]),
    };
    Ok(enc(match picked {
        Some(v) => json!({"canceled": false, "filePaths": v.into_iter().map(to_s).collect::<Vec<_>>()}),
        None => json!({"canceled": true, "filePaths": []}),
    }))
}
