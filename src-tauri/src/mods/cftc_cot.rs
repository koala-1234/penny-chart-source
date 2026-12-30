//! Port of the `cftc-cot.cjs` glue (`rust-host/proxy/cftc-cot.cjs`): `cot:history` on top of `penny_core::cftc_cot`
//! (download, cache in userData/cot-cache, stale fallback). No known differences.
use super::market_common::{arg, envelope, or_obj};
use crate::ipc::{Ctx, Router};
use penny_core::cftc_cot::Cot;
use std::sync::{Arc, OnceLock};

static SVC: OnceLock<Arc<Cot>> = OnceLock::new();

pub fn register(r: &mut Router, ctx: &Arc<Ctx>) {
    let svc = SVC.get_or_init(|| Arc::new(Cot::new(&ctx.user_data))).clone();
    r.handle("cot:history", move |c| {
        let svc = svc.clone();
        async move { Ok(envelope(svc.history(&or_obj(arg(&c, 0))).await)) }
    });
}
