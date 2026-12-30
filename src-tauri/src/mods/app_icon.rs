//! Port of `app-icon.cjs`: the app id and icon of every window.
//! [`APP_ID`] / [`app_id`] (`local.pennychart.rust.desktop`, `.dev` for a development run), [`file`] (the installed
//! `app.ico` next to the exe, else `assets/app.ico` of the app root), [`apply_process`] (AppUserModelID of the process:
//! main.rs calls it at boot). Window icons are set when wins.rs creates the window (`icon` option, default assets/app.ico).
//! Difference: Electron's per-window `setAppDetails` (relaunch command / icon in the taskbar property store) is not done:
//! the process-wide AppUserModelID is (STAGE10-TODO(app-icon): IPropertyStore per window needs more `windows` features).
use crate::ipc::Ctx;
use std::path::PathBuf;

pub const APP_ID: &str = "local.pennychart.rust.desktop";

/// `app.isPackaged`: the installed layout (stage-pack puts the app files into `<exe dir>/app`).
pub fn packaged() -> bool {
    crate::ipc::exe_dir().join("app").is_dir()
}
/// `APP_ID` (development runs get `.dev`)
pub fn app_id() -> String {
    if packaged() {
        APP_ID.to_string()
    } else {
        format!("{APP_ID}.dev")
    }
}
/// `file()`: absolute icon path.
pub fn file(ctx: &Ctx) -> PathBuf {
    let real = crate::ipc::exe_dir().join("app.ico");
    if packaged() && real.is_file() {
        real
    } else {
        ctx.root.join("assets").join("app.ico")
    }
}
/// The `icon` option as the window modules pass it to win_common (relative to the app root when it is the bundled one).
pub fn option(ctx: &Ctx) -> String {
    let f = file(ctx);
    match f.strip_prefix(&ctx.root) {
        Ok(rel) => rel.to_string_lossy().replace('\\', "/"),
        Err(_) => f.to_string_lossy().to_string(),
    }
}
/// `app.setAppUserModelId(APP_ID)` for the process.
pub fn apply_process() {
    #[cfg(windows)]
    {
        let _ = crate::win32::set_user_model_id(&app_id());
    }
}
