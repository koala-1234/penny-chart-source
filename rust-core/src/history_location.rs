//! Port of history-location.cjs: config file, install choice file, pending folder move, retention.
//! The first-run folder dialog stays in rust-host/proxy/history-location.cjs; resolveRoot is split into
//! `resolve_prepare` (everything before the dialog) and `resolve_finish` (everything after it).
//! Messages of failing fs calls are Rust io error texts, not Node's (ENOENT: ...).
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};

#[path = "prefs_jsjson.rs"]
pub mod jsjson;
use jsjson as js;

pub const SUB: &str = "chart-history-v1";
type R<T> = Result<T, String>;

fn config_path(user: &str) -> PathBuf { Path::new(user).join("history-location.json") }

/// readConfig: parsed content, or None for a missing / unreadable / invalid file.
pub fn read_config(user: &str) -> Option<Value> { js::read_json(&config_path(user)) }

pub fn has_existing_data(root: &str) -> bool {
    ["settings.json", "app-preferences.json", "layout.json", "chart-history-v1"].iter().any(|n| Path::new(root).join(n).exists())
}

/// path.win32.isAbsolute
fn is_absolute(p: &str) -> bool {
    let u: Vec<char> = p.chars().collect();
    let slash = |c: char| c == '/' || c == '\\';
    match u.first() { None => false, Some(c) if slash(*c) => true, _ => u.len() > 2 && u[0].is_ascii_alphabetic() && u[1] == ':' && slash(u[2]) }
}

pub fn read_install_choice(root: &str) -> Option<String> {
    let b = std::fs::read(Path::new(root).join("history-location.choice")).ok()?;
    let text = if b.len() >= 2 && b[0] == 255 && b[1] == 254 {
        let units: Vec<u16> = b[2..].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        String::from_utf16_lossy(&units)
    } else { String::from_utf8_lossy(&b).into_owned() };
    let t = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let v = js::trim(t);
    if is_absolute(v) && !v.chars().any(|c| (c as u32) < 0x20) { Some(v.to_string()) } else { None }
}

pub fn write_config(user: &str, cfg: &Value) -> R<()> {
    let file = config_path(user);
    let tmp = format!("{}.{}.tmp", file.display(), std::process::id());
    js::write_atomic(&file, Path::new(&tmp), &js::stringify(cfg, 2))
}

/// path.resolve for the comparison in applyPendingMove.
fn node_resolve(p: &str) -> String {
    let abs = std::path::absolute(p).unwrap_or_else(|_| PathBuf::from(p)).to_string_lossy().into_owned();
    let t = abs.trim_end_matches(['\\', '/']);
    if t.len() < 3 && abs.len() >= 3 { abs } else { t.to_string() }
}

fn copy_tree(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for e in std::fs::read_dir(src)? {
        let e = e?; let (s, d) = (e.path(), dst.join(e.file_name()));
        if e.file_type()?.is_dir() { copy_tree(&s, &d)?; } else if !d.exists() { std::fs::copy(&s, &d)?; }
    }
    Ok(())
}

fn path_arg<'a>(v: &'a Value) -> R<&'a str> {
    v.as_str().ok_or_else(|| format!("The \"path\" argument must be of type string. Received {}", js::to_js_string(v)))
}

/// Moves `<from>/chart-history-v1` to `<to>/chart-history-v1` (copy without overwriting, then delete the source).
fn apply_pending_move(from: &Value, to: &Value) -> R<()> {
    let (src, dst) = (Path::new(path_arg(from)?).join(SUB), Path::new(path_arg(to)?).join(SUB));
    let (rs, rd) = (node_resolve(&src.to_string_lossy()), node_resolve(&dst.to_string_lossy()));
    if rs == rd || !src.exists() { return Ok(()); }
    std::fs::create_dir_all(path_arg(to)?).map_err(|e| e.to_string())?;
    let prefix = format!("{}\\", rs.to_lowercase());
    if rd.to_lowercase().starts_with(&prefix) { return Err(format!("Cannot copy \\\\?\\{}\\ to a subdirectory of self \\\\?\\{}", rs, rd)); }
    copy_tree(&src, &dst).map_err(|e| e.to_string())?;
    match std::fs::remove_dir_all(&src) { Ok(()) => Ok(()), Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()), Err(e) => Err(e.to_string()) }
}

/// resolveRoot up to the folder dialog: the install choice file and the existing-data shortcut.
/// Returns the config when there is one, else None (the caller may then ask the user).
pub fn resolve_prepare(user: &str, existing: Option<bool>) -> R<Option<Value>> {
    let existing = existing.unwrap_or_else(|| has_existing_data(user));
    let mut cfg = read_config(user).filter(|c| js::truthy(Some(c)));
    if cfg.is_none() {
        if let Some(choice) = read_install_choice(user) {
            std::fs::create_dir_all(&choice).map_err(|e| e.to_string())?;
            let mut m = Map::new(); m.insert("root".into(), Value::String(choice));
            let c = Value::Object(m);
            write_config(user, &c)?;
            std::fs::remove_file(Path::new(user).join("history-location.choice")).map_err(|e| e.to_string())?;
            cfg = Some(c);
        }
    }
    if cfg.is_none() && existing {
        let mut m = Map::new(); m.insert("root".into(), Value::String(user.to_string()));
        let c = Value::Object(m);
        write_config(user, &c)?;
        cfg = Some(c);
    }
    Ok(cfg)
}

/// resolveRoot after the dialog: pending move, then the folder itself. Returns (root, warning to console.warn).
pub fn resolve_finish(user: &str, cfg: Option<Value>) -> R<(String, Option<String>)> {
    let fallback = Value::String(user.to_string());
    let mut cfg = cfg.filter(|c| js::truthy(Some(c)));
    let mut root = match cfg.as_ref().and_then(|c| js::get(c, "root")).filter(|v| js::truthy(Some(v))) { Some(r) => r.clone(), None => fallback.clone() };
    let mut warn = None;
    let pending = cfg.as_ref().and_then(|c| js::get(c, "pendingMoveFrom")).filter(|v| js::truthy(Some(v))).cloned();
    if let Some(from) = pending {
        if let Err(e) = apply_pending_move(&from, &root) {
            warn = Some(format!("history move failed: {}", e));
            root = from.clone();
            if let Some(Value::Object(m)) = cfg.as_mut() { m.insert("root".into(), root.clone()); }
        }
        if let Some(Value::Object(m)) = cfg.as_mut() { m.shift_remove("pendingMoveFrom"); }
        write_config(user, cfg.as_ref().unwrap())?;
    }
    let root_s = match &root { Value::String(s) if !s.is_empty() && std::fs::create_dir_all(s).is_ok() => s.clone(), _ => user.to_string() };
    Ok((root_s, warn))
}

/// schedule(app, {from, to, move})
pub fn schedule(user: &str, opts: &Value) -> R<()> {
    let retention = read_config(user).and_then(|c| js::get(&c, "retention").cloned()).filter(|v| js::truthy(Some(v)));
    let mut cfg = Map::new();
    if let Some(to) = js::get(opts, "to") { cfg.insert("root".into(), to.clone()); }
    if js::truthy(js::get(opts, "move")) { if let Some(f) = js::get(opts, "from") { cfg.insert("pendingMoveFrom".into(), f.clone()); } }
    if let Some(r) = retention { cfg.insert("retention".into(), r); }
    write_config(user, &Value::Object(cfg))
}

pub fn read_retention(user: &str) -> u8 {
    let v = js::to_number(read_config(user).as_ref().and_then(|c| js::get(c, "retention")));
    if v == 1.0 || v == 2.0 || v == 3.0 { v as u8 } else { 1 }
}

pub fn write_retention(user: &str, level: f64) -> R<u8> {
    if !(level == 1.0 || level == 2.0 || level == 3.0) { return Err("retention level must be 1, 2 or 3".into()); }
    let mut cfg = read_config(user).filter(|c| js::truthy(Some(c))).unwrap_or_else(|| { let mut m = Map::new(); m.insert("root".into(), Value::String(user.to_string())); Value::Object(m) });
    if let Value::Object(m) = &mut cfg { m.insert("retention".into(), js::num(level)); }
    write_config(user, &cfg)?;
    Ok(level as u8)
}
