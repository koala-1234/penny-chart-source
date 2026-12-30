// Stage 10: every `src/mods/<name>.rs` that has `pub fn register(` is compiled in and registered automatically
// (generated `$OUT_DIR/mods_gen.rs`), so parallel porters never edit a shared list.
// PENNY_MODS=a,b limits the build to those modules plus the ones in `src/mods/INTEGRATED.txt` (a porter builds only
// its own work-in-progress files next to the finished ones).
use std::fmt::Write as _;

fn main() {
    println!("cargo:rerun-if-env-changed=PENNY_MODS");
    println!("cargo:rerun-if-changed=src/mods");
    let only: Option<Vec<String>> = std::env::var("PENNY_MODS").ok().filter(|s| !s.trim().is_empty()).map(|s| {
        let mut v: Vec<String> = s.split(',').map(|x| x.trim().to_string()).collect();
        if let Ok(t) = std::fs::read_to_string("src/mods/INTEGRATED.txt") {
            v.extend(t.lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty() && !l.starts_with('#')));
        }
        v
    });
    let mut names: Vec<String> = std::fs::read_dir("src/mods")
        .unwrap()
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let p = e.path();
            let name = p.file_stem()?.to_str()?.to_string();
            (p.extension()? == "rs" && name != "mod").then_some(name)
        })
        .filter(|n| only.as_ref().is_none_or(|o| o.contains(n)))
        .collect();
    names.sort();
    let mut src = String::new();
    let mut reg = String::from("pub fn register_generated(r: &mut crate::ipc::Router, ctx: &std::sync::Arc<crate::ipc::Ctx>) {\n");
    for n in &names {
        let path = std::path::Path::new("src/mods").join(format!("{n}.rs"));
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        let abs = std::fs::canonicalize(&path).unwrap();
        let abs = abs.to_string_lossy().replace(std::path::MAIN_SEPARATOR, "/");
        let abs = abs.trim_start_matches("//?/");
        writeln!(src, "#[path = \"{abs}\"] pub mod {n};").unwrap();
        if text.contains("pub fn register(") {
            writeln!(reg, "    {n}::register(r, ctx);").unwrap();
        }
    }
    reg.push_str("}\n");
    src.push_str(&reg);
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("mods_gen.rs");
    std::fs::write(out, src).unwrap();
    tauri_build::build()
}
