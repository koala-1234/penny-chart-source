//! While part of the app still runs in the Node sidecar, Rust handlers that need state owned by a JS module
//! (e.g. `app.openalgoSecurity.locked`) ask the sidecar through the reserved channel `__host:get`
//! (registered by rust-host/sidecar.cjs). Once that module is in Rust the call is replaced by the Rust state.
use serde_json::Value;

pub async fn get(ctx: &crate::ipc::Ctx, path: &str) -> Value {
    let Some(h) = ctx.app.as_ref().and_then(crate::host::host) else { return Value::Null };
    if !h.has_sidecar() {
        return Value::Null;
    }
    let args = serde_json::json!([path]).to_string();
    match h.request("invoke", 0, "__host:get", args).await {
        Ok(s) => serde_json::from_str(&s).unwrap_or(Value::Null),
        Err(_) => Value::Null,
    }
}

/// `app.openalgoSecurity?.locked` — security is in Rust now (`mods/security.rs`), so no sidecar round trip.
pub async fn security_locked(_ctx: &crate::ipc::Ctx) -> bool {
    super::security::locked()
}
