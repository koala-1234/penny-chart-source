//! Port of `chart-capture.cjs` ("사진찍기"): `capture:save` (PNG to Pictures\Penny Chart), `capture:copy` (clipboard),
//! `capture:data` (base64 PNG), `capture:reveal`. Window pixels come from WebView2:
//! - whole page / a rectangle: `ICoreWebView2::CapturePreview` (PNG of the visible page at device pixels), cropped here
//!   with the same DIP math as Electron's `capturePage(rect)` (CSS px x page zoom, clipped to the content size);
//! - `beyond` (area past the viewport): DevTools `Page.captureScreenshot` with `captureBeyondViewport` through
//!   `ICoreWebView2::CallDevToolsProtocolMethod`, same parameters as the JS `webContents.debugger` call.
//! `width`/`height` are the PNG's pixel size (Electron's capturePage image is a 1x bitmap of device pixels, same numbers).
//! Headless harness: there is no window, so every capture answers the "no window" error like the JS with no
//! BrowserWindow; `PENNY_PATH_PICTURES` replaces the Pictures folder and the shell actions are no-ops.
//! Real-app check: `rust-host/tests/manual-s10-capture.js` (paste into the main window's devtools console).
use super::ext_common::{envelope, media_dir, node_dirname, node_join, node_resolve, null_read, open_path, safe_file_name, show_item_in_folder, stamp, truthy};
use super::main_locale::l;
use crate::ipc::{is_undef, Ctx, Router};
use crate::jsutil::js_string;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;

pub fn folder(ctx: &Ctx) -> String {
    node_join(&[&media_dir(ctx, "pictures").to_string_lossy(), "Penny Chart"])
}

/// `Number(v)` for a rect field.
pub fn js_number(v: Option<&Value>) -> f64 {
    match v {
        None => f64::NAN,
        Some(Value::Null) => 0.0,
        Some(Value::Bool(b)) => *b as u8 as f64,
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(s)) => {
            let t = super::ext_common::trim(s);
            if t.is_empty() { 0.0 } else { t.parse::<f64>().unwrap_or(f64::NAN) }
        }
        Some(a @ Value::Array(_)) => js_number(Some(&Value::String(js_string(a)))),
        Some(Value::Object(_)) => f64::NAN,
    }
}

/// A captured picture: PNG bytes and pixel size.
pub struct Shot {
    pub png: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

/// PNG -> RGBA8 (width, height, pixels).
pub fn decode_rgba(png_bytes: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
    let mut dec = png::Decoder::new(std::io::Cursor::new(png_bytes));
    dec.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = dec.read_info().map_err(|e| e.to_string())?;
    let mut buf = vec![0; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).map_err(|e| e.to_string())?;
    let (w, h) = (info.width, info.height);
    let px = (w * h) as usize;
    let rgba = match info.color_type {
        png::ColorType::Rgba => buf[..px * 4].to_vec(),
        png::ColorType::Rgb => buf[..px * 3].chunks(3).flat_map(|c| [c[0], c[1], c[2], 255]).collect(),
        png::ColorType::Grayscale => buf[..px].iter().flat_map(|g| [*g, *g, *g, 255]).collect(),
        png::ColorType::GrayscaleAlpha => buf[..px * 2].chunks(2).flat_map(|c| [c[0], c[0], c[0], c[1]]).collect(),
        png::ColorType::Indexed => return Err("indexed png".into()),
    };
    Ok((w, h, rgba))
}

pub fn encode_png(w: u32, h: u32, rgba: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, w, h);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut wr = enc.write_header().map_err(|e| e.to_string())?;
        wr.write_image_data(rgba).map_err(|e| e.to_string())?;
    }
    Ok(out)
}

/// Cut a device-pixel rectangle out of a PNG (clipped to the picture).
pub fn crop_png(png_bytes: &[u8], x: u32, y: u32, w: u32, h: u32) -> Result<Shot, String> {
    let (iw, ih, rgba) = decode_rgba(png_bytes)?;
    let x = x.min(iw);
    let y = y.min(ih);
    let w = w.min(iw - x);
    let h = h.min(ih - y);
    let mut out = Vec::with_capacity((w * h * 4) as usize);
    for row in y..y + h {
        let s = ((row * iw + x) * 4) as usize;
        out.extend_from_slice(&rgba[s..s + (w * 4) as usize]);
    }
    Ok(Shot { png: encode_png(w, h, &out)?, width: w, height: h })
}

fn png_size(b: &[u8]) -> Option<(u32, u32)> {
    (b.len() >= 24 && &b[..8] == b"\x89PNG\r\n\x1a\n").then(|| (u32::from_be_bytes(b[16..20].try_into().unwrap()), u32::from_be_bytes(b[20..24].try_into().unwrap())))
}

/// The DIP rectangle Electron's `capturePage` gets for a CSS rect (JS: zoom, clip to the content size, min 8x8).
pub fn rect_dip(nums: [f64; 4], zoom: f64, cw: f64, ch: f64) -> Result<(f64, f64, f64, f64), String> {
    let x = (nums[0] * zoom).floor().max(0.0);
    let y = (nums[1] * zoom).floor().max(0.0);
    let width = (cw - x).min((nums[2] * zoom).ceil());
    let height = (ch - y).min((nums[3] * zoom).ceil());
    if width < 8.0 || height < 8.0 {
        return Err(l("en103.main.capture.noChart"));
    }
    Ok((x, y, width, height))
}

#[cfg(windows)]
mod wv2 {
    use webview2_com::Microsoft::Web::WebView2::Win32::COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_PNG;
    use webview2_com::{CallDevToolsProtocolMethodCompletedHandler, CapturePreviewCompletedHandler};
    use windows62::core::{HSTRING, PCWSTR};
    use windows62::Win32::System::Com::{IStream, STATFLAG_NONAME, STATSTG, STREAM_SEEK_SET};

    unsafe fn read_stream(s: &IStream) -> Result<Vec<u8>, String> {
        let mut st = STATSTG::default();
        s.Stat(&mut st, STATFLAG_NONAME).map_err(|e| e.to_string())?;
        s.Seek(0, STREAM_SEEK_SET, None).map_err(|e| e.to_string())?;
        let size = st.cbSize as usize;
        let mut buf = vec![0u8; size];
        let mut read = 0u32;
        s.Read(buf.as_mut_ptr() as *mut _, size as u32, Some(&mut read)).ok().map_err(|e| e.to_string())?;
        buf.truncate(read as usize);
        Ok(buf)
    }

    /// `CapturePreview` (PNG of the visible page, device pixels) and the page zoom factor.
    pub async fn capture_preview(win: &tauri::WebviewWindow) -> Result<(Vec<u8>, f64), String> {
        let (tx, rx) = tokio::sync::oneshot::channel::<Result<(Vec<u8>, f64), String>>();
        win.with_webview(move |pw| unsafe {
            let ctrl = pw.controller();
            let mut zoom = 1.0f64;
            if ctrl.ZoomFactor(&mut zoom).is_err() || !(zoom > 0.0) {
                zoom = 1.0;
            }
            let wv = match ctrl.CoreWebView2() {
                Ok(w) => w,
                Err(e) => {
                    let _ = tx.send(Err(e.to_string()));
                    return;
                }
            };
            let Some(stream) = windows62::Win32::UI::Shell::SHCreateMemStream(None) else {
                let _ = tx.send(Err("SHCreateMemStream failed".into()));
                return;
            };
            let s2 = stream.clone();
            let handler = CapturePreviewCompletedHandler::create(Box::new(move |hr| {
                let r = hr.map_err(|e| e.to_string()).and_then(|_| read_stream(&s2));
                let _ = tx.send(r.map(|b| (b, zoom)));
                Ok(())
            }));
            // on failure the handler is dropped unused and the receiver below reports it
            let _ = wv.CapturePreview(COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_PNG, &stream, &handler);
        })
        .map_err(|e| e.to_string())?;
        rx.await.map_err(|_| "CapturePreview failed".to_string())?
    }

    /// DevTools `Page.captureScreenshot` -> PNG bytes.
    pub async fn cdp_screenshot(win: &tauri::WebviewWindow, params: String) -> Result<Vec<u8>, String> {
        let (tx, rx) = tokio::sync::oneshot::channel::<Result<String, String>>();
        win.with_webview(move |pw| unsafe {
            let wv = match pw.controller().CoreWebView2() {
                Ok(w) => w,
                Err(e) => {
                    let _ = tx.send(Err(e.to_string()));
                    return;
                }
            };
            let handler = CallDevToolsProtocolMethodCompletedHandler::create(Box::new(move |hr, json| {
                let _ = tx.send(hr.map(|_| json).map_err(|e| e.to_string()));
                Ok(())
            }));
            let m = HSTRING::from("Page.captureScreenshot");
            let p = HSTRING::from(params.as_str());
            let _ = wv.CallDevToolsProtocolMethod(PCWSTR(m.as_ptr()), PCWSTR(p.as_ptr()), &handler);
        })
        .map_err(|e| e.to_string())?;
        let text = rx.await.map_err(|_| "Page.captureScreenshot failed".to_string())??;
        let v: serde_json::Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD.decode(v["data"].as_str().unwrap_or("")).map_err(|e| e.to_string())
    }
}

/// `grab(event, rect, beyond, whole)` for a window: the picture as Electron would return it.
#[cfg(windows)]
pub async fn grab_window(win: &tauri::WebviewWindow, rect: Option<&Value>, beyond: bool, whole: bool) -> Result<Shot, String> {
    let minimized = || win.is_minimized().unwrap_or(false);
    if whole {
        let mut last: Option<Vec<u8>> = None;
        for i in 0..2 {
            if minimized() {
                break;
            }
            match wv2::capture_preview(win).await {
                Ok((b, _)) if png_size(&b).is_some_and(|(w, h)| w > 0 && h > 0) => {
                    last = Some(b);
                    break;
                }
                Ok(_) => {}
                Err(e) if i == 1 => return Err(e),
                Err(_) => {}
            }
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        }
        let Some(b) = last else { return Err(l("en103.main.capture.minimized")) };
        let (w, h) = png_size(&b).unwrap();
        return Ok(Shot { png: b, width: w, height: h });
    }
    let r = rect.filter(|r| truthy(Some(r))).cloned().unwrap_or_else(|| json!({}));
    let g = |k: &str| r.as_object().and_then(|o| o.get(k)).filter(|v| !is_undef(v));
    let nums = [js_number(g("x")), js_number(g("y")), js_number(g("width")), js_number(g("height"))];
    if nums.iter().any(|v| !v.is_finite()) {
        return Err(l("en103.main.capture.badArea"));
    }
    if beyond {
        let params = json!({"format": "png", "captureBeyondViewport": true,
            "clip": {"x": nums[0].max(0.0), "y": nums[1].max(0.0), "width": nums[2].ceil(), "height": nums[3].ceil(), "scale": 1}});
        let b = wv2::cdp_screenshot(win, params.to_string()).await?;
        let Some((w, h)) = png_size(&b).filter(|(w, h)| *w > 0 && *h > 0) else { return Err(l("en103.main.capture.noCapture")) };
        return Ok(Shot { png: b, width: w, height: h });
    }
    let sf = win.scale_factor().unwrap_or(1.0);
    let inner = win.inner_size().map_err(|e| e.to_string())?;
    let (cw, ch) = ((inner.width as f64 / sf).round(), (inner.height as f64 / sf).round());
    if minimized() {
        return Err(l("en103.main.capture.minimized"));
    }
    let (png_all, zoom) = wv2::capture_preview(win).await?;
    let (x, y, w, h) = rect_dip(nums, zoom, cw, ch)?;
    let shot = crop_png(&png_all, (x * sf).round() as u32, (y * sf).round() as u32, (w * sf).round() as u32, (h * sf).round() as u32)?;
    if shot.width == 0 || shot.height == 0 {
        return Err(l("en103.main.capture.minimized"));
    }
    Ok(shot)
}

async fn grab(c: &crate::ipc::Call, p: &Value) -> Result<Shot, String> {
    let win = c.ctx.app.as_ref().and_then(|app| {
        use tauri::Manager as _;
        app.get_webview_window(&crate::wins::label(c.win))
    });
    let Some(_win) = win else { return Err(l("en103.main.capture.noWindow")) };
    let g = |k: &str| p.as_object().and_then(|o| o.get(k)).filter(|v| !is_undef(v));
    #[cfg(windows)]
    {
        grab_window(&_win, g("rect"), truthy(g("beyond")), truthy(g("whole"))).await
    }
    #[cfg(not(windows))]
    {
        let _ = g;
        Err(l("en103.main.capture.noCapture"))
    }
}

fn first(c: &crate::ipc::Call) -> Option<Value> {
    c.args.first().filter(|v| !is_undef(v)).cloned()
}

/// 4.0.14 (user): 증시나침반's "이미지 저장" goes to the Desktop ({dir: "desktop"}); everything else stays in Pictures\Penny Chart.
/// `PENNY_PATH_DESKTOP` replaces the Desktop in tests; an unreachable Desktop falls back to the Pictures folder.
pub fn desktop_folder(ctx: &Ctx) -> String {
    if let Some(p) = std::env::var_os("PENNY_PATH_DESKTOP").filter(|s| !s.is_empty()) {
        return PathBuf::from(p).to_string_lossy().into_owned();
    }
    let mut d: Option<PathBuf> = None;
    if let Some(app) = &ctx.app {
        use tauri::Manager as _;
        d = app.path().desktop_dir().ok();
    }
    let d = d.unwrap_or_else(|| std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_default().join("Desktop"));
    if d.is_dir() { d.to_string_lossy().into_owned() } else { folder(ctx) }
}

pub fn save_png(ctx: &Ctx, name: Option<&Value>, png_bytes: &[u8]) -> Result<String, String> {
    save_png_in(folder(ctx), name, png_bytes)
}

pub fn save_png_in(dir: String, name: Option<&Value>, png_bytes: &[u8]) -> Result<String, String> {
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    // two shots in the same second get -2, -3 ... instead of overwriting each other
    let base = node_join(&[&dir, &format!("Penny-{}-{}", safe_file_name(name), stamp())]);
    let mut file = format!("{base}.png");
    let mut n = 2;
    while std::path::Path::new(&file).exists() {
        file = format!("{base}-{n}.png");
        n += 1;
    }
    std::fs::write(&file, png_bytes).map_err(|e| e.to_string())?;
    Ok(file)
}

fn put_image(ctx: &Ctx, shot: &Shot) -> Result<(), String> {
    let Some(app) = &ctx.app else { return Err(l("en103.main.capture.noClip")) };
    use tauri_plugin_clipboard_manager::ClipboardExt as _;
    let (w, h, rgba) = decode_rgba(&shot.png)?;
    app.clipboard().write_image(&tauri::image::Image::new_owned(rgba, w, h)).map_err(|e| e.to_string())
}

pub fn reveal(ctx: &Ctx, p: &Value) -> Result<Value, String> {
    let f = p.as_object().and_then(|o| o.get("file")).filter(|v| !is_undef(v));
    let file = node_resolve(&if truthy(f) { js_string(f.unwrap()) } else { String::new() });
    let dir = folder(ctx);
    if node_dirname(&file) != node_resolve(&dir) || !std::path::Path::new(&file).exists() {
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        open_path(ctx, &dir);
        return Ok(json!({"opened": dir}));
    }
    show_item_in_folder(ctx, &file);
    Ok(json!({"revealed": file}))
}

pub fn register(r: &mut Router, _ctx: &Arc<Ctx>) {
    for ch in ["capture:save", "capture:copy", "capture:data", "capture:reveal"] {
        r.handle(ch, move |c| async move {
            // async (event, p = {}): undefined -> {}, null -> TypeError on the first property read
            let p = first(&c).map(crate::ipc::unwrap).unwrap_or_else(|| json!({}));
            if p.is_null() {
                return Ok(envelope(Err(null_read(if ch == "capture:reveal" { "file" } else { "rect" }))));
            }
            let res: Result<Value, String> = async {
                match ch {
                    "capture:reveal" => reveal(&c.ctx, &p),
                    _ => {
                        let shot = grab(&c, &p).await?;
                        match ch {
                            "capture:save" => {
                                let mut dir = if p.get("dir").and_then(|v| v.as_str()) == Some("desktop") { desktop_folder(&c.ctx) } else { folder(&c.ctx) };
                                // 4.0.14 (user): 증시나침반 "전체 캡처" puts its pictures in one new folder ({folder: "증시나침반 2026-12-18 14-05"}).
                                // Letters (any script), digits, space, - _ . only: never a path.
                                if let Some(sub) = p.get("folder").and_then(|v| v.as_str()) {
                                    let clean: String = sub.chars().filter(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_' | '.')).take(80).collect();
                                    let clean = clean.trim().trim_matches('.').to_string();
                                    if !clean.is_empty() {
                                        dir = PathBuf::from(&dir).join(clean).to_string_lossy().into_owned();
                                    }
                                }
                                let file = save_png_in(dir, p.get("name"), &shot.png)?;
                                Ok(json!({"file": file, "width": shot.width, "height": shot.height}))
                            }
                            "capture:copy" => {
                                put_image(&c.ctx, &shot)?;
                                Ok(json!({"width": shot.width, "height": shot.height}))
                            }
                            _ => {
                                use base64::Engine as _;
                                Ok(json!({"base64": base64::engine::general_purpose::STANDARD.encode(&shot.png), "width": shot.width, "height": shot.height}))
                            }
                        }
                    }
                }
            }
            .await;
            Ok(envelope(res))
        });
    }
}
