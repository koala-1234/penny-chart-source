//! Port of `window-style.cjs`: the native parts of every window (background colour, the strip behind the window buttons)
//! follow the light/dark `style` preference. [`install`] paints every known window now, every new one right after it is
//! created ([`paint_new`], Electron's `browser-window-created` + setImmediate) and all again on each preferences change.
//! "Every window" = the windows the host created (win_common) plus the main window; sidecar-only windows are left alone.
//! The dark colours are the window's creation `backgroundColor` and its frameless strip colour (`__pennyBar`, default #181818).
use super::win_common as wc;
use crate::ipc::Ctx;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

/// `LIGHT`: (bg, bar, symbol)
pub const LIGHT: (&str, &str, &str) = ("#f9f6ee", "#f9f5ec", "#524e43");

static INSTALLED: AtomicBool = AtomicBool::new(false);
static FAKE_CTX: OnceLock<Arc<Ctx>> = OnceLock::new();
fn style() -> &'static Mutex<String> {
    static S: OnceLock<Mutex<String>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(String::new()))
}

/// `paint(win, style)`
pub fn paint(ctx: &Ctx, win: u64, style: &str) {
    if !wc::alive(ctx, win) {
        return;
    }
    let Some((bg, bar, _)) = wc::style_info(win) else { return };
    let light = style == "light";
    wc::set_background_color(ctx, win, if light { LIGHT.0 } else { &bg });
    wc::set_overlay(ctx, win, if light { LIGHT.1 } else { &bar }, if light { LIGHT.2 } else { "#c1c1c1" });
}
fn paint_all(ctx: &Ctx, s: &str) {
    for w in wc::known_windows() {
        paint(ctx, w, s);
    }
}
/// A window was just created (after its creator set the strip colour: deferred like setImmediate).
pub fn paint_new(ctx: &Ctx, win: u64) {
    if !INSTALLED.load(Ordering::SeqCst) {
        return;
    }
    let s = style().lock().unwrap().clone();
    let Some(app) = ctx.app.clone() else {
        // headless contract run: the same deferral on the harness runtime
        if let Some(c) = FAKE_CTX.get().cloned() {
            tokio::spawn(async move {
                tokio::task::yield_now().await;
                paint(&c, win, &s);
            });
        }
        return;
    };
    tauri::async_runtime::spawn(async move {
        tokio::task::yield_now().await;
        if let Some(h) = crate::host::host(&app) {
            paint(&h.ctx, win, &s);
        }
    });
}
fn style_of(p: &Value) -> String {
    p.get("style").map(crate::jsutil::js_string).unwrap_or_else(|| "undefined".into())
}
/// `installWindowStyle(preferences)` (preferences = app_preferences)
pub fn install(ctx: &Arc<Ctx>) {
    if INSTALLED.swap(true, Ordering::SeqCst) {
        return;
    }
    let s = style_of(&super::app_preferences::get());
    *style().lock().unwrap() = s.clone();
    paint_all(ctx, &s);
    let ctx2 = ctx.clone();
    super::app_preferences::on_change(move |p| {
        let s = style_of(p);
        *style().lock().unwrap() = s.clone();
        paint_all(&ctx2, &s);
    });
}

pub fn register(r: &mut crate::ipc::Router, ctx: &Arc<Ctx>) {
    // sidecar stand-in (hosted/window-style.cjs): main.cjs called installWindowStyle(preferences)
    r.handle("__win:style-install", |c| async move {
        install(&c.ctx);
        Ok(json!(true))
    });
    if !wc::test_mode(ctx) {
        return;
    }
    // [style]: paint every known window (install / onChange of the JS, with a fixed style)
    r.handle("__test:win:style", |c| async move {
        let s = wc::arg(&c, 0).map(|v| crate::jsutil::js_string(&v)).unwrap_or_default();
        let _ = FAKE_CTX.set(c.ctx.clone());
        INSTALLED.store(true, Ordering::SeqCst);
        *style().lock().unwrap() = s.clone();
        paint_all(&c.ctx, &s);
        Ok(Value::Null)
    });
}
