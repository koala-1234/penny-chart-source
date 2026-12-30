//! Port of `toss-flow.cjs` (Toss investor-trading + program-trades records -> one screen model). The logic was ported in
//! stage 2 (`rust-core/src/toss_flow.rs`, contract-toss-flow.cjs); this file is the host-side entry with the localized
//! note, for toss_backend (`flow:toss`) and anything else that needs `normalizeTossFlow`. No IPC channels.
//! Differences: none known.
use serde_json::Value;

/// `normalizeTossFlow({investor, program, symbol, now})`
pub fn normalize_toss_flow(investor: &Value, program: &Value, symbol: &Value, now: f64) -> Result<Value, String> {
    penny_core::toss_flow::normalize(investor, program, symbol, now, &super::main_locale::l("en103.main.tossFlow.note")).map_err(|e| e.to_string())
}
/// `num(v)`
pub fn num(v: &Value) -> Option<f64> {
    penny_core::toss_flow::num_value(v)
}
/// `kstDay(now)`
pub fn kst_day(now: f64) -> String {
    penny_core::toss_flow::kst_day(now)
}
