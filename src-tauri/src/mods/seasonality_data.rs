//! Port of the `seasonality-data.cjs` IPC (`registerSeasonalityIpc`, wired by toss-backend.cjs with
//! cacheDir = userData/seasonality): `market:seasonality` on top of `penny_core::seasonality_data`. No known differences.
use super::market_common::{arg, field, now_ms, str_or_empty};
use crate::ipc::{Ctx, Router};
use penny_core::seasonality_data::Seasonality;
use serde_json::json;
use std::sync::{Arc, OnceLock};

static SVC: OnceLock<Arc<Seasonality>> = OnceLock::new();

pub fn register(r: &mut Router, ctx: &Arc<Ctx>) {
    let svc = SVC.get_or_init(|| Arc::new(Seasonality::new(Some(ctx.user_data.join("seasonality"))))).clone();
    r.handle("market:seasonality", move |c| {
        let svc = svc.clone();
        async move {
            let p = arg(&c, 0);
            let symbol = str_or_empty(field(&p, "symbol"));
            Ok(match svc.get(&symbol, now_ms()).await {
                Ok(v) => json!({"ok": true, "data": crate::ipc::wrap(v)}),
                Err(e) => json!({"ok": false, "error": {"message": e.message, "code": e.code.unwrap_or_default(), "status": e.status.unwrap_or(0)}}),
            })
        }
    });
}
