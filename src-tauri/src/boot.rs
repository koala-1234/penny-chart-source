//! Stage 10.7: the Node-free boot (main.cjs retirement). Selected by `PENNY_NATIVE_BOOT=1` or `--native-boot`; without it
//! main.rs starts the Node sidecar exactly as before. The order follows main.cjs (the spec):
//!
//! | main.cjs | here |
//! |---|---|
//! | stdio-guard `install()` | [`pre_tauri`]: `host::install_stdio_guard` |
//! | gpu-safe `apply()` (before any window) | [`pre_tauri`]: `host::gpu_apply(error_log::gpu_on())` |
//! | `app.setAppUserModelId(APP_ID)` | [`pre_tauri`]: `app_icon::apply_process` |
//! | test flags -> no auto history | [`pre_tauri`]: `OPENALGO_NO_AUTO_HISTORY=1` when `dev_control::test_mode()` |
//! | `requestSingleInstanceLock` / `second-instance` | main.rs: single-instance plugin -> `background::open()` |
//! | `pennyHadUserData = hasExistingData(userData)` | [`setup`]: `app_preferences::set_had_user_data` |
//! | `bundle-files.applyPendingFiles(userData)` | [`setup`] (before any module reads its settings) |
//! | `instance.json` marker / will-quit removal | [`setup`] `takeover::write_marker`, main.rs Exit `takeover::remove_marker` |
//! | toss-backend `resolveRoot({interactive:autoHistory})`, cancel = stop | [`setup`]: `history_location::resolve_root` before the router |
//! | every `register(...)` of whenReady | `ipc::build` -> `mods::register_all` (+ [`register`]: app:test-mode, transfer:restart) |
//! | vault `start()` (strong mode unlock window) | [`run`]: `vault::start` before the splash |
//! | splash `open` / `status` | [`run`]: `splash::open` (not in test / offline runs) |
//! | `window-style(preferences)` | [`run`]: `window_style::install` |
//! | `background(preferences,{enabled,test})` | [`run`]: `background::start(!test || verifyBackground, verifyBackground)` |
//! | `new BrowserWindow(...)`, fit-window | [`run`]: `window_manager::create_main_window` |
//! | `security.boot(win, loadFile)` | [`run`]: `window_manager::load_main` (the lock is gone since 2.0.49: `security::locked()` is false) |
//! | `injectIdentity` on load + did-finish-load | [`run`]: [`inject_identity`] |
//! | splash wait for `window.ready` (15 s), show, `windowManager.restore()` | [`run`] |
//! | `window-all-closed` -> `if(!keepAlive()) quit()` | main.rs `ExitRequested` |
//! | quit order (before-quit / will-quit) | main.rs `Exit`: `background::quit_sequence` |
use crate::ipc::{Ctx, Router};
use crate::mods::{self, main_locale::l, win_common as wc};
use serde_json::json;
use std::sync::Arc;
use tauri::{AppHandle, Manager};

/// `PENNY_NATIVE_BOOT=1` or `--native-boot`, or an app folder without main.cjs (the Node-free install). `PENNY_NATIVE_BOOT=0` forces the sidecar.
pub fn native() -> bool {
    static N: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *N.get_or_init(|| match std::env::var("PENNY_NATIVE_BOOT").as_deref() {
        Ok("1") | Ok("true") => true,
        Ok("0") | Ok("false") => false,
        // no main.cjs next to the app files (the Node-free install) = nothing for a sidecar to run
        _ => std::env::args().any(|a| a == "--native-boot") || !crate::host::app_root().join("main.cjs").is_file(),
    })
}

/// A main.cjs `--<name>` flag, also as a dev-control verify run (`--dev-verify <name>`).
fn flag(name: &str) -> bool {
    mods::dev_control::ENABLED
        && (std::env::args().any(|a| a.strip_prefix("--") == Some(name)) || mods::dev_control::verify_name().as_deref() == Some(name))
}
fn verify_background() -> bool {
    flag("verify-background") || flag("verify-background-performance")
}
/// main.cjs `test||verifyToss`: any --verify* / --smoke* / --probe* run.
fn test() -> bool {
    mods::dev_control::test_mode()
}

/// Before the Tauri builder (no webview exists yet). Single-threaded: env changes are safe here.
pub fn pre_tauri() {
    crate::host::install_stdio_guard();
    let _ = mods::error_log::gpu_expire();
    let active = crate::host::gpu_apply(mods::error_log::gpu_on());
    mods::error_log::GPU_ACTIVE.store(active, std::sync::atomic::Ordering::SeqCst);
    mods::app_icon::apply_process();
    if test() && std::env::var_os("OPENALGO_NO_AUTO_HISTORY").is_none() {
        // main.cjs: autoHistory:!test&&!verifyToss&&!OPENALGO_NO_AUTO_HISTORY (toss_backend reads only the env var)
        std::env::set_var("OPENALGO_NO_AUTO_HISTORY", "1");
    }
}

/// Tauri `setup` of the native boot: userData preparation, router, host (no sidecar), then the async window start.
pub fn setup(app: &AppHandle) -> Result<(), String> {
    crate::host::log(&format!("native boot: setup at {} ms", crate::host::uptime_ms()));
    crate::host::ui_probe(app);
    let root = crate::host::app_root();
    let user = crate::ipc::user_data_dir();
    let _ = std::fs::create_dir_all(&user);
    let user_s = user.to_string_lossy().into_owned();
    let had = mods::history_location::has_existing_data(&user_s);
    mods::app_preferences::set_had_user_data(had);
    mods::bundle_files::apply_pending_files(&user);
    mods::main_locale::init(&root, &user);
    // toss-backend's resolveRoot: the first-run folder question (only when automatic history is on), before the
    // history store is built by the router.
    let interactive = std::env::var_os("OPENALGO_NO_AUTO_HISTORY").is_none();
    match mods::history_location::resolve_root(Some(app), &user_s, interactive, Some(had)) {
        Ok(_) => {}
        Err(mods::history_location::ResolveError::Cancelled(m)) => return Err(format!("cancelled: {m}")),
        Err(mods::history_location::ResolveError::Fs(e)) => crate::host::log(&format!("history root: {e}")),
    }
    crate::host::log(&format!("native boot: userData ready at {} ms", crate::host::uptime_ms()));
    let (ctx, router) = crate::ipc::build(Some(app), root.clone());
    crate::host::log(&format!("native boot: router at {} ms", crate::host::uptime_ms()));
    let h = crate::host::Host::start_native(app.clone(), root, ctx.clone(), router);
    app.manage(h);
    mods::takeover::write_marker(&ctx.user_data, &ctx.version);
    tauri::async_runtime::spawn(run(ctx));
    Ok(())
}

/// main.cjs `whenReady` from the splash to the shown main window.
async fn run(ctx: Arc<Ctx>) {
    let test = test();
    let offline = std::env::var_os("OPENALGO_OFFLINE_TEST").is_some();
    // vault.cjs start(): strong mode asks for the passphrase before the main window (and before any secret is read lazily)
    if mods::vault::start(&ctx, !test && !offline).await {
        crate::host::log("native boot: vault unlock window closed, quitting");
        if let Some(app) = &ctx.app {
            app.exit(0);
        }
        return;
    }
    // The routes (and these stores) were built before the passphrase window: open what was sealed then. discord_alerts and
    // grok_settings try their secret again at every use; asking here covers alarms that fire before any page asks.
    if let Some(d) = mods::discord_alerts::service() {
        d.status();
    }
    mods::relay_client::reopen();
    crate::host::log(&format!("native boot: vault ok at {} ms", crate::host::uptime_ms()));
    let splash = if test || offline { None } else { Some(mods::splash::open(&ctx).await) };
    if let Some(s) = &splash {
        s.status(&l("en103.main.main.splashSettings"));
    }
    crate::host::log(&format!("native boot: splash {} at {} ms", splash.is_some(), crate::host::uptime_ms()));
    mods::window_style::install(&ctx);
    let id = mods::window_manager::create_main_window(&ctx, splash.is_none());
    mods::vault::other_window_created(&ctx);
    crate::host::log(&format!("native boot: main window {id} created at {} ms", crate::host::uptime_ms()));
    let vb = verify_background();
    mods::background::start(!test || vb, vb);
    {
        let c = ctx.clone();
        wc::on(id, "did-finish-load", move |_| inject_identity(&c, id));
    }
    if let Some(s) = &splash {
        s.status(&l("en103.main.main.splashLoad"));
    }
    let t0 = crate::host::uptime_ms();
    crate::host::log(&format!("native boot: loading main at {t0} ms"));
    match mods::window_manager::load_main(&ctx, id).await {
        Ok(()) => crate::host::log(&format!("native boot: main window {id} loaded at {} ms", crate::host::uptime_ms())),
        Err(e) => crate::host::log(&format!("native boot: main window load failed after {} ms: {e}", crate::host::uptime_ms() - t0)),
    }
    if let Some(s) = &splash {
        s.status(&l("en103.main.main.splashChart"));
        let _ = tokio::time::timeout(std::time::Duration::from_secs(15), wc::eval(&ctx, id, "window.ready.then(()=>true)")).await;
    }
    if wc::alive(&ctx, id) {
        wc::show(&ctx, id);
        wc::focus(&ctx, id);
    }
    if let Some(s) = &splash {
        s.close();
    }
    if !test {
        match wc::eval(&ctx, id, "window.ready.then(()=>true)").await {
            Ok(_) => mods::window_manager::restore(&ctx).await,
            Err(e) => crate::host::log(&format!("native boot: {e}")),
        }
    }
}

/// main.cjs `injectIdentity`: version in the app mark / about box / footer, the creator link.
fn inject_identity(ctx: &Arc<Ctx>, id: u64) {
    let v = json!(ctx.version).to_string();
    let koala = json!(l("en103.main.main.koala")).to_string();
    let code = format!(
        "{{const v={v};const link=()=>{{const a=document.createElement('a');a.textContent='X.dorytossy';a.href='https://x.com/dorytossy';a.target='_blank';a.rel='noopener noreferrer';a.onclick=e=>{{e.preventDefault();void window.tossDesk?.openLink({{id:'creator'}});}};return a;}};const m=document.querySelector('.app-mark');if(m)m.title='Penny Chart '+v;const e=document.querySelector('#aboutVersion');if(e)e.textContent=v;const f=document.querySelector('#appVersionFooter');if(f)f.replaceChildren(document.createTextNode('Penny Chart '+v+' · '+{koala}),link());const w=document.querySelector('#aboutAuthor');if(w)w.replaceChildren(document.createTextNode({koala}),link());const c=document.querySelector('#aboutContact');if(c)c.replaceChildren(link());}}"
    );
    wc::eval_detached(ctx, id, &code);
}

/// The IPC channels main.cjs registered itself (only in the native boot; with the sidecar main.cjs still has them).
pub fn register(r: &mut Router, _ctx: &Arc<Ctx>) {
    r.on_sync("app:test-mode", |_c| Ok(json!(mods::dev_control::test_mode())));
    r.handle("transfer:restart", |_c| async move {
        mods::background::restart();
        Ok(json!({"ok": true}))
    });
}
