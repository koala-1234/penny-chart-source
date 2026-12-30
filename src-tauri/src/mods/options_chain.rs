//! Port of the `options-chain.cjs` IPC (`registerOptionsIpc`, wired by toss-backend.cjs with cacheDir = userData/options,
//! default Nasdaq fallback on): `market:options-levels` on top of `penny_core::options_chain`. No known differences.
use super::market_common::{arg, field, now_ms, or_obj, str_or_empty};
use crate::ipc::{Ctx, Router};
use penny_core::options_chain::OptionsChain;
use serde_json::json;
use std::sync::{Arc, OnceLock};

static SVC: OnceLock<Arc<OptionsChain>> = OnceLock::new();

pub fn register(r: &mut Router, ctx: &Arc<Ctx>) {
    let svc = SVC.get_or_init(|| Arc::new(OptionsChain::new(Some(ctx.user_data.join("options")), true))).clone();
    r.handle("market:options-levels", move |c| {
        let svc = svc.clone();
        async move {
            // service.get(p?.symbol, p||{})
            let p = arg(&c, 0);
            let symbol = str_or_empty(field(&p, "symbol"));
            Ok(match svc.get(&symbol, &or_obj(p), now_ms()).await {
                Ok(v) => json!({"ok": true, "data": crate::ipc::wrap(v)}),
                Err(e) => json!({"ok": false, "error": {"message": e.message, "code": e.code.unwrap_or_default(), "status": e.status.unwrap_or(0)}}),
            })
        }
    });
}
