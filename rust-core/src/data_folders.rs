//! Port of the logic of data-folders.cjs (export folder memory in data-folders.json). Dialog/shell/IPC stay in the JS proxy.
use std::path::Path;

/// Node `path.win32.isAbsolute` (the app only runs on Windows; Rust's own is_absolute rejects "\foo").
pub fn is_absolute(p: &str) -> bool {
    let b: Vec<char> = p.chars().collect();
    match b.as_slice() {
        [] => false,
        [c, ..] if *c == '/' || *c == '\\' => true,
        [d, ':', s, ..] if d.is_ascii_alphabetic() && (*s == '/' || *s == '\\') => true,
        _ => false,
    }
}
fn is_dir(p: &str) -> bool { std::fs::metadata(p).map(|m| m.is_dir()).unwrap_or(false) }

/// Saved export folder if it still is an absolute existing directory, else `documents`.
pub fn export_folder(config_file: &Path, documents: &str) -> String {
    if let Ok(text) = std::fs::read_to_string(config_file) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
            if let Some(p) = v.get("exportFolder").and_then(|x| x.as_str()) {
                if is_absolute(p) && is_dir(p) { return p.to_string(); }
            }
        }
    }
    documents.to_string()
}

pub enum Remember { Ok, /// not absolute or not a directory (JS throws the localized "check" message)
    Check, /// statSync failed: "ENOENT" or "UNKNOWN" (what libuv reports for e.g. unreachable network paths)
    Stat(String), Write(String) }

pub fn remember_export_folder(config_file: &Path, folder: &str) -> Remember {
    if !is_absolute(folder) { return Remember::Check; }
    match std::fs::metadata(folder) { Err(e) => return Remember::Stat(if matches!(e.raw_os_error(), Some(2 | 3 | 15 | 123 | 161 | 206 | 267)) { "ENOENT".into() } else { "UNKNOWN".into() } /* libuv ENOENT codes */), Ok(m) if !m.is_dir() => return Remember::Check, _ => {} }
    let text = serde_json::to_string_pretty(&serde_json::json!({ "exportFolder": folder })).unwrap();
    match std::fs::write(config_file, text) { Ok(_) => Remember::Ok, Err(e) => Remember::Write(e.to_string()) }
}
