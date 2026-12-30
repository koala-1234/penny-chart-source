//! Stage 10 integrator wiring between ported modules (the cross-module hooks the JS did in main.cjs / registerToss),
//! kept in one place so no porter's file has to change. Only hooks that need nothing from main.rs live here; window,
//! dialog, quit and start-order wiring is 10.7 (main.rs).
//! - relay-client -> lan-sync: `name` / `lanKill` ops (JS: `app.pennyLanSync.name`, `app.pennyLanSync.kill()`), answered by
//!   `lan_sync::relay_hook_op`; other ops fall through to relay_client's own handling (its hook result Err = not mine).
//! - lan-sync -> toss-backend: the phone's read-only `/market tossGet` proxy (JS: `tossRequest(path)`).
//! - 10.7 bg: relay-client `notify` op -> host desktop notification (toast; JS `new Notification({title, body, silent})`),
//!   transfer `app.openalgoStopBackground` -> `background::stop_background`, toss-stream `keepAlive` ->
//!   `background::keep_alive`, security restart (`app.relaunch(); app.openalgoBackground.quit()`) -> `background::restart`.
//!   relay `vaultWipe` -> `vault::wipe_all` (native boot).
//!   The quit order itself is `background::quit_sequence` (main.rs awaits it at exit).
use crate::ipc::{Ctx, Router};
use serde_json::Value;
use std::sync::Arc;

pub fn register(_r: &mut Router, ctx: &Arc<Ctx>) {
    // no desktop notifications from the headless contract harness
    let gui = ctx.app.is_some();
    super::relay_client::set_hook(Arc::new(move |op: String, arg: Value| {
        Box::pin(async move {
            if op == "notify" {
                let s = |k: &str| arg.get(k).and_then(Value::as_str).unwrap_or("").to_string();
                let silent = arg.get("silent") == Some(&Value::Bool(true));
                let (title, body) = (s("title"), s("body"));
                if gui {
                    let _ = tokio::task::spawn_blocking(move || crate::host::toast::show(&title, &body, silent, None)).await;
                }
                return Ok(Value::Null);
            }
            // relay "wipe" command: vault.cjs wipeAll (only when the Rust vault owns the keys, i.e. the native boot)
            if op == "vaultWipe" && (!gui || crate::boot::native()) {
                super::vault::wipe_all();
                return Ok(Value::Null);
            }
            match super::lan_sync::relay_hook_op(&op).await {
                Some(r) => r,
                None => Err("not lan-sync".to_string()),
            }
        })
    }));
    super::transfer::set_stop_background(Arc::new(|| Box::pin(super::background::stop_background())));
    super::toss_stream::set_keep_alive(Arc::new(super::background::keep_alive));
    super::security::set_restart_hook(super::background::restart);
    super::lan_sync::set_toss_request(super::toss_backend::lan_toss_request());
}
