//! Port of `clipboard-image.cjs` (channels `clipboard:has-image`, `clipboard:read-image`, `clipboard:write-image`).
//! Trusted sender = a window showing the app's own pages (the JS checked `file://.../renderer/`; the host serves
//! `renderer/` at `http://tauri.localhost/` or `tauri://localhost/`). In the headless harness there is no window, so
//! every call takes the untrusted path, which is what the contract test compares.
//! Host clipboard: reading uses tauri_plugin_clipboard_manager (image -> PNG, text); writing image + drawings text in
//! ONE clipboard transaction (Electron `clipboard.write({image,text})`) uses Win32 directly (CF_DIB + "PNG" + CF_UNICODETEXT),
//! because the plugin replaces the clipboard on every write. PNG bytes are re-encoded, so they differ from Electron's.
use super::main_locale::t;
use crate::ipc::{Ctx, Router};
use serde_json::{json, Value};
use std::sync::Arc;

const MARK: &str = "\"openalgo-charts/drawings\"";
const MAX_TEXT: usize = 2 * 1024 * 1024;

fn l10n(k: &str) -> String {
    t(k, &[])
}

/// The sender window shows one of the app's own pages.
pub fn trusted(ctx: &Ctx, win: u64) -> bool {
    use tauri::Manager as _;
    let Some(app) = ctx.app.as_ref() else { return false };
    let Some(w) = app.get_webview_window(&crate::wins::label(win)) else { return false };
    let Ok(u) = w.url() else { return false };
    matches!((u.scheme(), u.host_str()), ("http" | "https", Some("tauri.localhost")) | ("tauri", Some("localhost")))
}

pub fn encode_png(rgba: &[u8], w: u32, h: u32) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    {
        let mut e = png::Encoder::new(&mut out, w, h);
        e.set_color(png::ColorType::Rgba);
        e.set_depth(png::BitDepth::Eight);
        let mut wr = e.write_header().map_err(|e| e.to_string())?;
        wr.write_image_data(rgba).map_err(|e| e.to_string())?;
    }
    Ok(out)
}
/// PNG -> RGBA8 (None = not an image: `nativeImage.createFromBuffer(...).isEmpty()`).
pub fn decode_png(bytes: &[u8]) -> Option<(Vec<u8>, u32, u32)> {
    let mut d = png::Decoder::new(std::io::Cursor::new(bytes));
    d.set_transformations(png::Transformations::normalize_to_color8() | png::Transformations::ALPHA);
    let mut r = d.read_info().ok()?;
    let mut buf = vec![0; r.output_buffer_size()];
    let info = r.next_frame(&mut buf).ok()?;
    buf.truncate(info.buffer_size());
    let rgba = match info.color_type {
        png::ColorType::Rgba => buf,
        png::ColorType::GrayscaleAlpha => buf.chunks(2).flat_map(|c| [c[0], c[0], c[0], c[1]]).collect(),
        png::ColorType::Rgb => buf.chunks(3).flat_map(|c| [c[0], c[1], c[2], 255]).collect(),
        png::ColorType::Grayscale => buf.iter().flat_map(|&g| [g, g, g, 255]).collect(),
        _ => return None,
    };
    (info.width > 0 && info.height > 0).then_some((rgba, info.width, info.height))
}

fn read_text(ctx: &Ctx) -> String {
    use tauri_plugin_clipboard_manager::ClipboardExt as _;
    ctx.app.as_ref().and_then(|a| a.clipboard().read_text().ok()).unwrap_or_default()
}

#[cfg(windows)]
pub fn has_image() -> bool {
    use windows::Win32::System::DataExchange::{IsClipboardFormatAvailable, RegisterClipboardFormatW};
    unsafe {
        let png = RegisterClipboardFormatW(windows::core::w!("PNG"));
        [8u32, 2, 17, png].iter().any(|f| *f != 0 && IsClipboardFormatAvailable(*f).is_ok())
    }
}
#[cfg(not(windows))]
pub fn has_image() -> bool {
    false
}

/// Image (as CF_DIB and "PNG") and text in one clipboard transaction.
#[cfg(windows)]
pub fn write_image_and_text(png_bytes: &[u8], rgba: &[u8], w: u32, h: u32, text: &str) -> Result<(), String> {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, RegisterClipboardFormatW, SetClipboardData};
    use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
    // BITMAPINFOHEADER (40 bytes) + bottom-up BGRA rows
    let mut dib = Vec::with_capacity(40 + rgba.len());
    for v in [40u32, w, h] {
        dib.extend_from_slice(&v.to_le_bytes());
    }
    dib.extend_from_slice(&1u16.to_le_bytes());
    dib.extend_from_slice(&32u16.to_le_bytes());
    dib.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
    dib.extend_from_slice(&((w * h * 4) as u32).to_le_bytes());
    dib.extend_from_slice(&[0u8; 16]);
    for row in (0..h as usize).rev() {
        for px in rgba[row * w as usize * 4..(row + 1) * w as usize * 4].chunks(4) {
            dib.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
        }
    }
    let mut utf16: Vec<u8> = text.encode_utf16().chain(std::iter::once(0)).flat_map(|u| u.to_le_bytes()).collect();
    utf16.shrink_to_fit();
    let put = |fmt: u32, data: &[u8]| -> Result<(), String> {
        unsafe {
            let g = GlobalAlloc(GMEM_MOVEABLE, data.len().max(1)).map_err(|e| e.to_string())?;
            let p = GlobalLock(g) as *mut u8;
            if p.is_null() {
                return Err("GlobalLock failed".into());
            }
            std::ptr::copy_nonoverlapping(data.as_ptr(), p, data.len());
            let _ = GlobalUnlock(g);
            SetClipboardData(fmt, Some(HANDLE(g.0))).map(|_| ()).map_err(|e| e.to_string())
        }
    };
    unsafe {
        let mut tries = 0;
        while OpenClipboard(None).is_err() {
            tries += 1;
            if tries > 10 {
                return Err("clipboard is busy".into());
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let r = (|| {
            EmptyClipboard().map_err(|e| e.to_string())?;
            put(8, &dib)?;
            let png_fmt = RegisterClipboardFormatW(windows::core::w!("PNG"));
            if png_fmt != 0 {
                put(png_fmt, png_bytes)?;
            }
            put(13, &utf16)
        })();
        let _ = CloseClipboard();
        r
    }
}
#[cfg(not(windows))]
pub fn write_image_and_text(_png: &[u8], _rgba: &[u8], _w: u32, _h: u32, _text: &str) -> Result<(), String> {
    Err("clipboard image write needs Windows".into())
}

fn read_image(ctx: &Ctx, win: u64) -> Result<Value, String> {
    use tauri_plugin_clipboard_manager::ClipboardExt as _;
    if !trusted(ctx, win) {
        return Err(l10n("en103.main.clip.paste"));
    }
    let app = ctx.app.as_ref().unwrap();
    let Ok(img) = app.clipboard().read_image() else { return Ok(Value::Null) };
    if img.width() == 0 || img.height() == 0 {
        return Ok(Value::Null);
    }
    let bytes = encode_png(img.rgba(), img.width(), img.height())?;
    let text = read_text(ctx);
    let drawings = if crate::jsutil::len16(&text) <= MAX_TEXT && text.contains(MARK) { json!(text) } else { crate::ipc::undef() };
    Ok(json!({"bytes": crate::ipc::bytes(&bytes), "mime": "image/png", "drawingsText": drawings}))
}

fn write_image(ctx: &Ctx, win: u64, p: &Value) -> Result<(), String> {
    if !trusted(ctx, win) {
        return Err(l10n("en103.main.clip.window"));
    }
    let bytes = p
        .get("bytes")
        .and_then(|b| crate::ipc::get_bytes(b).or_else(|| b.as_array().map(|a| a.iter().map(|x| x.as_f64().unwrap_or(0.0) as i64 as u8).collect())))
        .unwrap_or_default();
    if bytes.is_empty() {
        return Err(l10n("en103.main.clip.size"));
    }
    let Some((rgba, w, h)) = decode_png(&bytes) else { return Err(l10n("en103.main.clip.source")) };
    let text = read_text(ctx);
    if crate::jsutil::len16(&text) > MAX_TEXT || !text.contains(MARK) {
        return Err(l10n("en103.main.clip.noData"));
    }
    write_image_and_text(&bytes, &rgba, w, h, &text)
}

pub fn register(r: &mut Router, _ctx: &Arc<Ctx>) {
    r.handle("clipboard:has-image", |c| async move { Ok(json!(trusted(&c.ctx, c.win) && has_image())) });
    r.handle("clipboard:read-image", |c| async move {
        Ok(match read_image(&c.ctx, c.win) {
            Ok(data) => json!({"ok": true, "data": data}),
            Err(message) => json!({"ok": false, "error": {"message": message}}),
        })
    });
    r.handle("clipboard:write-image", |c| async move {
        let p = c.args.first().cloned().unwrap_or(Value::Null);
        Ok(match write_image(&c.ctx, c.win, &p) {
            Ok(()) => json!({"ok": true}),
            Err(message) => json!({"ok": false, "error": {"message": message}}),
        })
    });
}
