//! Port of `safe-load.cjs`: loads an app page into a secondary window with 3 tries (400 / 800 / 1200 ms apart), writes every
//! failure to `<userData>/window-load-errors.log` (`<ISO time> <version> <name> <what>\n`, same bytes) and to the error log
//! (`{source:'window', kind:'load'}`); when it still fails the window is destroyed, graphics compatibility mode is switched on
//! for the next start (unless already on) and the person gets the same dialog (ko/en), whose first button restarts.
//! Differences: Tauri reports no load error, so a failed load is a 30 s timeout (win_common::load); the renderer-crash
//! reload (`render-process-gone`, at most 2) is done in wins.rs (`reload_dead_page`).
//! Contract mode: the error log and gpu-safe calls are logged (`error-record`, `gpu-set`, `relaunch`) instead of done.
use super::win_common as wc;
use crate::ipc::Ctx;
use serde_json::{json, Value};
use std::io::Write as _;
use std::sync::Arc;

fn log_file(ctx: &Ctx) -> std::path::PathBuf {
    ctx.user_data.join("window-load-errors.log")
}

/// `log(name, what)`
pub fn log(ctx: &Ctx, name: &str, what: &str) {
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(log_file(ctx)) {
        let _ = f.write_all(format!("{} {} {name} {what}\n", wc::iso_now(), ctx.version).as_bytes());
    }
    let message = format!("{name}: {what}");
    if wc::fake(ctx) {
        wc::flog(json!({"op": "error-record", "source": "window", "kind": "load", "message": message}));
    } else {
        super::error_log::record("window", "load", &message, "", "");
    }
}

fn gpu_active(ctx: &Ctx) -> bool {
    if wc::fake(ctx) {
        wc::fake_gpu_active()
    } else {
        super::error_log::GPU_ACTIVE.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// The dialog texts (`TEXT[language()]`): (title, restart, later, body).
pub fn texts(ctx: &Ctx, name: &str, err: &str) -> (String, String, String, String) {
    let file = log_file(ctx).to_string_lossy().to_string();
    if super::main_locale::language() == "en" {
        ("Could not open the window".into(), "Restart in compatibility mode".into(), "Later".into(),
         format!("The {name} page could not be loaded.\n\n{err}\n\nThis is often a graphics driver that draws new windows black, so the next start uses graphics compatibility mode (no hardware acceleration). Press 'Restart in compatibility mode'. If it still happens, check whether antivirus or security software blocks Penny Chart's new windows.\n\nLog: {file}"))
    } else {
        ("창을 열지 못했습니다".into(), "호환 모드로 다시 시작".into(), "나중에".into(),
         format!("{name} 화면을 불러오지 못했습니다.\n\n{err}\n\n그래픽 드라이버와 맞지 않아 새 창이 까맣게 나오는 경우가 많아, 다음부터는 그래픽 호환 모드(하드웨어 가속 끔)로 켭니다. '호환 모드로 다시 시작'을 누르세요. 그래도 계속되면 백신·보안 프로그램이 Penny Chart의 새 창을 막고 있지 않은지 확인해 주세요.\n\n기록: {file}"))
    }
}

/// `gpu.relaunch()` (through the normal quit order)
pub fn relaunch(ctx: &Ctx) {
    if wc::fake(ctx) {
        wc::flog(json!({"op": "relaunch"}));
        return;
    }
    super::background::restart();
}

/// `loadPage(win, file, name)` -> loaded. `file` like `renderer/screener.html`.
pub async fn load_page(ctx: &Arc<Ctx>, win: u64, file: &str, name: &str) -> bool {
    let mut last: Option<String> = None;
    for i in 0..3u64 {
        if !wc::alive(ctx, win) {
            break;
        }
        match wc::load(ctx, win, file, &[]).await {
            Ok(()) => {
                if i > 0 {
                    log(ctx, name, &format!("loaded on try {}", i + 1));
                }
                return true;
            }
            Err(e) => {
                log(ctx, name, &format!("try {}: {e}", i + 1));
                last = Some(e);
                tokio::time::sleep(std::time::Duration::from_millis(400 * (i + 1))).await;
            }
        }
    }
    let err = last.unwrap_or_default();
    let (title, restart, later, body) = texts(ctx, name, &err);
    if wc::alive(ctx, win) {
        wc::destroy(ctx, win);
    }
    let active = gpu_active(ctx);
    if !active {
        let reason = format!("{name}: {}", crate::jsutil::slice16(&err, 120));
        if wc::fake(ctx) {
            wc::flog(json!({"op": "gpu-set", "value": true, "reason": reason}));
        } else {
            super::error_log::gpu_set(true, &reason);
        }
    }
    let buttons: Vec<Value> = if active { vec![json!("OK")] } else { vec![json!(restart), json!(later)] };
    let options = json!({"type": "error", "title": title, "message": title, "detail": body, "buttons": buttons, "defaultId": 0, "cancelId": 1});
    if wc::fake(ctx) {
        if wc::message_box(ctx, options).await == 0 && !active {
            relaunch(ctx);
        }
    } else {
        let ctx2 = ctx.clone();
        tauri::async_runtime::spawn(async move {
            if wc::message_box(&ctx2, options).await == 0 && !active {
                relaunch(&ctx2);
            }
        });
    }
    false
}

pub fn register(r: &mut crate::ipc::Router, ctx: &Arc<Ctx>) {
    if !wc::test_mode(ctx) {
        return;
    }
    // [win, file, name] -> loadPage result
    r.handle("__test:win:safe-load", |c| async move {
        let id = wc::arg(&c, 0).and_then(|v| v.as_u64()).unwrap_or(0);
        let file = wc::arg(&c, 1).map(|v| crate::jsutil::js_string(&v)).unwrap_or_default();
        let name = wc::arg(&c, 2).map(|v| crate::jsutil::js_string(&v)).unwrap_or_default();
        Ok(json!(load_page(&c.ctx, id, &file, &name).await))
    });
}
