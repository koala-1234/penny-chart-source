//! Stage 10: modules of the old Electron main process that now run in the host. One file per JS module
//! (`<name>.cjs` -> `<name with _>.rs`); a file with `pub fn register(r, ctx)` is picked up by build.rs.
//! Nobody edits this file to add a module.
include!(concat!(env!("OUT_DIR"), "/mods_gen.rs"));

pub fn register_all(r: &mut crate::ipc::Router, ctx: &std::sync::Arc<crate::ipc::Ctx>) {
    register_generated(r, ctx);
}
