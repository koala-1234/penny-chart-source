//! Port of the `previous-close.cjs` glue (`rust-host/proxy/previous-close.cjs`): `quotes:lastSession` and
//! `quotes:previousClose` on top of `penny_core::previous_close` (lookups, memory caches, 4-worker batches). No known differences.
use super::market_common::{arg, fail, ok};
use crate::ipc::{Ctx, Router};
use penny_core::previous_close as core;
use std::sync::Arc;

pub fn register(r: &mut Router, _ctx: &Arc<Ctx>) {
    r.handle("quotes:lastSession", |c| async move {
        Ok(match core::quotes_last_session(&arg(&c, 0)).await {
            Ok(v) => ok(v),
            Err(e) => fail(e.message),
        })
    });
    r.handle("quotes:previousClose", |c| async move {
        Ok(match core::quotes_previous_close(&arg(&c, 0)).await {
            Ok(v) => ok(v),
            Err(e) => fail(e.message),
        })
    });
}
