//! Port of `watch-defaults.cjs`: the watch-list colour groups and the first-run seed list (watch-store, toss-backend).
//! No channels.
use serde_json::{json, Value};

pub const COLORS: [&str; 11] = ["red", "orange", "green", "blue", "purple", "yellow", "teal", "pink", "none", "crypto", "macro"];

/// `seed(watch)`: a saved list (even an empty one) is kept as it is.
pub fn seed(watch: &Value) -> Value {
    if watch.get("items").is_some_and(|i| i.is_array()) {
        return watch.clone();
    }
    json!({
        "items": [{"symbol": "005930", "name": "삼성전자", "label": "삼성전자", "color": "red"}],
        "names": {"red": "북마크"},
        "groupOrder": COLORS,
        "removedGroups": COLORS.iter().filter(|c| **c != "red").collect::<Vec<_>>(),
        "groupsVersion": 1,
        "seededVersion": 3
    })
}

pub fn register(r: &mut crate::ipc::Router, ctx: &std::sync::Arc<crate::ipc::Ctx>) {
    if !super::ui_common::harness(ctx) {
        return;
    }
    r.handle("__s10ui:watch", |c| async move {
        let a = crate::ipc::unwrap(c.arg(0).clone());
        Ok(json!({"seed": crate::ipc::wrap(seed(&a)), "COLORS": COLORS}))
    });
}
