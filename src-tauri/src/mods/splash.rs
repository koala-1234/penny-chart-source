//! Port of `splash.cjs`: the loading screen while the app starts (600x400, frameless, `renderer/splash.html?v=<version>&lang=<ko|en>`,
//! no preload; the host only sets its status line through `window.setStatus`). It shows on ready-to-show, closes itself
//! after 60 s at the latest, never navigates away. main.rs: `let s = splash::open(&ctx).await; s.status(..); s.close()`
//! (and `close()` at will-quit). The sidecar stand-in (hosted/splash.cjs) uses the `__win:splash` channel meanwhile.
use super::win_common as wc;
use crate::ipc::Ctx;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

pub struct Splash {
    ctx: Arc<Ctx>,
    win: u64,
    closed: AtomicBool,
    current: Mutex<String>,
}

impl Splash {
    fn paint(&self) {
        if !self.closed.load(Ordering::SeqCst) && wc::alive(&self.ctx, self.win) {
            let text = self.current.lock().unwrap().clone();
            wc::eval_detached(&self.ctx, self.win, &format!("window.setStatus&&window.setStatus({})", wc::s(&text)));
        }
    }
    /// `status(text)`
    pub fn status(&self, text: &str) {
        *self.current.lock().unwrap() = text.to_string();
        self.paint();
    }
    /// `close()`
    pub fn close(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        if wc::alive(&self.ctx, self.win) {
            wc::destroy(&self.ctx, self.win);
        }
    }
    pub fn window(&self) -> u64 {
        self.win
    }
}

/// `open({BrowserWindow, app})`
pub async fn open(ctx: &Arc<Ctx>) -> Arc<Splash> {
    let win = wc::alloc_id();
    let sp = Arc::new(Splash { ctx: ctx.clone(), win, closed: AtomicBool::new(false), current: Mutex::new(String::new()) });
    let o = json!({"width": 600, "height": 400, "frame": false, "resizable": false, "movable": true, "minimizable": false, "maximizable": false, "fullscreenable": false,
        "skipTaskbar": false, "show": false, "center": true, "backgroundColor": "#0e0e0e", "title": "Penny Chart",
        "webPreferences": {"sandbox": true, "contextIsolation": true, "nodeIntegration": false}});
    wc::create(ctx, win, &o, json!({"guard": "deny", "popups": false}));
    {
        let sp2 = sp.clone();
        wc::on(win, "did-finish-load", move |_| sp2.paint());
    }
    {
        let sp2 = sp.clone();
        wc::once(win, "ready-to-show", move |_| {
            if !sp2.closed.load(Ordering::SeqCst) && wc::alive(&sp2.ctx, sp2.win) {
                wc::show(&sp2.ctx, sp2.win);
            }
        });
    }
    let q = [("v", ctx.version.clone()), ("lang", super::main_locale::language().to_string())];
    if wc::fake(ctx) {
        let _ = wc::load(ctx, win, "renderer/splash.html", &q).await;
    } else {
        let ctx2 = ctx.clone();
        tauri::async_runtime::spawn(async move {
            let _ = wc::load(&ctx2, win, "renderer/splash.html", &q).await;
        });
        let sp2 = sp.clone();
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            sp2.close();
        });
    }
    sp
}

fn current() -> &'static Mutex<Option<Arc<Splash>>> {
    static C: OnceLock<Mutex<Option<Arc<Splash>>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(None))
}

pub fn register(r: &mut crate::ipc::Router, _ctx: &Arc<Ctx>) {
    // sidecar stand-in / tests: [op 'open'|'status'|'close', text?]
    r.handle("__win:splash", |c| async move {
        let op = wc::arg(&c, 0).map(|v| crate::jsutil::js_string(&v)).unwrap_or_default();
        match op.as_str() {
            "open" => {
                let sp = open(&c.ctx).await;
                let id = sp.window();
                *current().lock().unwrap() = Some(sp);
                Ok(json!(id))
            }
            "status" => {
                let text = wc::arg(&c, 1).map(|v| crate::jsutil::js_string(&v)).unwrap_or_else(|| "undefined".into());
                let sp = current().lock().unwrap().clone();
                if let Some(sp) = sp {
                    sp.status(&text);
                }
                Ok(Value::Null)
            }
            "close" => {
                let sp = current().lock().unwrap().take();
                if let Some(sp) = sp {
                    sp.close();
                }
                Ok(Value::Null)
            }
            _ => Err(crate::ipc::err("unknown splash op")),
        }
    });
}
