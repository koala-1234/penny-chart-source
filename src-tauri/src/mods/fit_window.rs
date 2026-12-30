//! Port of `fit-window.cjs`: keeps a window inside the work area of its screen. [`fit`] (same rules: not for maximized /
//! full-screen / minimized windows; minimum size shrunk to the work area; bounds clamped), [`attach`] (on ready-to-show,
//! 250 ms after did-finish-load, after display changes and when the window moves to another display).
//! Difference: Electron's `display-removed` has no Tauri event; a scale-factor change of the window
//! (`display-metrics-changed` from wins.rs) stands for both screen events.
use super::win_common as wc;
use crate::ipc::Ctx;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

fn n(v: &Value, k: &str) -> f64 {
    v.get(k).and_then(|x| x.as_f64()).unwrap_or(0.0)
}

/// `fit(win)` -> whether the bounds were changed.
pub fn fit(ctx: &Ctx, win: u64) -> bool {
    if !wc::alive(ctx, win) || wc::is_maximized(ctx, win) || wc::is_fullscreen(ctx, win) || wc::is_minimized(ctx, win) {
        return false;
    }
    let b = wc::bounds(ctx, win);
    let wa = wc::display_matching(ctx, &b)["workArea"].clone();
    let (mw, mh) = wc::min_size(win);
    if mw > n(&wa, "width") || mh > n(&wa, "height") {
        wc::set_min_size(ctx, win, mw.min(n(&wa, "width")), mh.min(n(&wa, "height")));
    }
    let width = n(&b, "width").min(n(&wa, "width"));
    let height = n(&b, "height").min(n(&wa, "height"));
    let x = n(&wa, "x").max(n(&b, "x").min(n(&wa, "x") + n(&wa, "width") - width));
    let y = n(&wa, "y").max(n(&b, "y").min(n(&wa, "y") + n(&wa, "height") - height));
    if x == n(&b, "x") && y == n(&b, "y") && width == n(&b, "width") && height == n(&b, "height") {
        return false;
    }
    wc::set_bounds(ctx, win, &json!({"x": x, "y": y, "width": width, "height": height}));
    true
}

/// `attach(win)`
pub fn attach(ctx: &Arc<Ctx>, win: u64) {
    let gen = Arc::new(AtomicU64::new(0));
    let later = {
        let (ctx, gen) = (ctx.clone(), gen.clone());
        Arc::new(move || {
            let g = gen.fetch_add(1, Ordering::SeqCst) + 1;
            let fake = wc::fake(&ctx);
            let (ctx, gen) = (ctx.clone(), gen.clone());
            let run = async move {
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                if gen.load(Ordering::SeqCst) == g {
                    fit(&ctx, win);
                }
            };
            if fake {
                tokio::spawn(run);
            } else {
                tauri::async_runtime::spawn(run);
            }
        })
    };
    {
        let ctx = ctx.clone();
        wc::once(win, "ready-to-show", move |_| {
            fit(&ctx, win);
        });
    }
    {
        let l = later.clone();
        wc::once(win, "did-finish-load", move |_| l());
    }
    {
        let l = later.clone();
        wc::on(win, "display-metrics-changed", move |_| l());
    }
    let display = Mutex::new(wc::display_matching(ctx, &wc::bounds(ctx, win))["id"].clone());
    {
        let (ctx, l) = (ctx.clone(), later.clone());
        wc::on(win, "move", move |_| {
            let id = wc::display_matching(&ctx, &wc::bounds(&ctx, win))["id"].clone();
            let mut d = display.lock().unwrap();
            if id != *d {
                *d = id;
                l();
            }
        });
    }
    wc::on(win, "closed", move |_| {
        gen.fetch_add(1, Ordering::SeqCst);
    });
    later();
}

pub fn register(r: &mut crate::ipc::Router, ctx: &Arc<Ctx>) {
    if !wc::test_mode(ctx) {
        return;
    }
    r.handle("__test:win:fit", |c| async move {
        let id = wc::arg(&c, 0).and_then(|v| v.as_u64()).unwrap_or(0);
        Ok(json!(fit(&c.ctx, id)))
    });
}
