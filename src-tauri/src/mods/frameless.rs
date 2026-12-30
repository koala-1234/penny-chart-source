//! Port of `frameless.cjs`: tool windows without the OS title bar (screener, backtest lab, help, TradingAgents ...).
//! [`options`] = the BrowserWindow options it adds, [`attach`] = on every `dom-ready` the strip CSS ([`css`]) and the title
//! strip script ([`SCRIPT`]) go into the page, same text as the JS. The window buttons themselves are drawn by the shim
//! (`titleBarOverlay`); `-webkit-app-region:drag` of the strip is the shim's drag emulation.
use super::win_common as wc;
use crate::ipc::Ctx;
use serde_json::{json, Value};
use std::sync::Arc;

/// Strip height; the window buttons are 1 px shorter.
pub const H: u32 = 32;

/// `options(color)` -> `{titleBarStyle:'hidden', titleBarOverlay:{color, symbolColor:'#c1c1c1', height:31}}`
pub fn options(color: &str) -> Value {
    json!({"titleBarStyle": "hidden", "titleBarOverlay": {"color": color, "symbolColor": "#c1c1c1", "height": H - 1}})
}

/// The CSS `attach` inserts.
pub fn css(color: &str) -> String {
    format!("html{{height:100%;overflow:hidden!important}}body{{margin:{H}px 0 0!important;padding-top:0!important;box-sizing:border-box!important;height:calc(100vh - {H}px)!important;overflow:auto}}#pennyTitleStrip{{position:fixed;top:0;left:0;right:0;height:{H}px;z-index:2147483647;box-sizing:border-box;padding:0 150px 0 12px;display:flex;align-items:center;background:{color};border-bottom:1px solid #262626;color:#9d9d9d;font:600 12px system-ui,'Segoe UI',sans-serif;-webkit-app-region:drag;user-select:none;white-space:nowrap;overflow:hidden;text-overflow:ellipsis}}html[data-style=light] #pennyTitleStrip{{background:#f9f5ec;border-bottom-color:#e9e0cb;color:#777162}}")
}

/// The title strip script `attach` runs after the CSS.
pub const SCRIPT: &str = "(()=>{if(document.getElementById('pennyTitleStrip'))return;const s=document.createElement('div');s.id='pennyTitleStrip';const t=()=>{s.textContent=document.title;};t();new MutationObserver(t).observe(document.querySelector('title')||document.head,{childList:true,subtree:true,characterData:true});document.body.prepend(s);})()";

/// `attach(win, color)`
pub fn attach(ctx: &Arc<Ctx>, win: u64, color: &str) {
    wc::set_bar(win, color);
    let (ctx, css) = (ctx.clone(), css(color));
    wc::on(win, "dom-ready", move |_| {
        wc::insert_css(&ctx, win, &css);
        wc::eval_detached(&ctx, win, SCRIPT);
    });
}

pub fn register(r: &mut crate::ipc::Router, ctx: &Arc<Ctx>) {
    if !wc::test_mode(ctx) {
        return;
    }
    r.handle("__test:win:frameless", |c| async move {
        let color = wc::arg(&c, 0).and_then(|v| v.as_str().map(String::from)).unwrap_or_else(|| "#141414".into());
        Ok(json!({"options": options(&color), "css": css(&color), "script": SCRIPT}))
    });
}
