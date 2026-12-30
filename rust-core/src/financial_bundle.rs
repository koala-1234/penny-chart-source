//! Port of financial-bundle.cjs: export / import of the cached financial files (sec-data-v1, fmp-data-v1, financial-data-v1) as one JSON bundle.
//! Blocking std::fs here; the napi binding runs it on a blocking thread so the JS side stays a Promise. Error texts are localized in JS (`msgs`).
use base64::Engine as _;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::Path;

#[path = "fin_common.rs"]
mod fin;
use fin::*;

const ROOTS: [&str; 3] = ["sec-data-v1", "fmp-data-v1", "financial-data-v1"];
const MAX: usize = 40 * 1024 * 1024;
const SUFFIX: &str = ".json.gz";

pub fn valid(name: &str) -> bool {
    if name.contains("..") {
        return false;
    }
    ROOTS.iter().any(|r| {
        name.strip_prefix(r).and_then(|rest| rest.strip_prefix('/')).map_or(false, |file| {
            file.len() > SUFFIX.len() && file.ends_with(SUFFIX) && file.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'^' | b'_' | b'-'))
        })
    })
}
fn hash(b: &[u8]) -> String {
    Sha256::digest(b).iter().map(|x| format!("{x:02x}")).collect()
}

/// Buffer.from(text, 'base64'): both alphabets, other characters skipped, stops at '='
fn lenient_b64(text: &str) -> Vec<u8> {
    let (mut out, mut acc, mut bits) = (Vec::new(), 0u32, 0);
    for c in text.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            _ => continue,
        };
        acc = (acc << 6) | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    out
}

pub fn collect(root: &Path, msgs: &Msgs) -> Result<Value, String> {
    let (mut files, mut bytes) = (Vec::new(), 0usize);
    for dir in ROOTS {
        let Ok(rd) = std::fs::read_dir(root.join(dir)) else { continue };
        for entry in rd {
            let name = entry.map_err(|e| e.to_string())?.file_name().to_string_lossy().into_owned();
            let rel = format!("{dir}/{name}");
            if !valid(&rel) {
                continue;
            }
            let full = root.join(&rel);
            let ft = std::fs::symlink_metadata(&full).map_err(|e| e.to_string())?.file_type();
            if !ft.is_file() || ft.is_symlink() {
                continue;
            }
            let b = std::fs::read(&full).map_err(|e| e.to_string())?;
            bytes += b.len();
            if bytes > MAX || files.len() >= 5000 {
                return Err(m(msgs, "en103.main.finbundle.tooMany"));
            }
            let mut o = Map::new();
            o.insert("path".into(), sv(&rel));
            o.insert("sha256".into(), sv(&hash(&b)));
            o.insert("data".into(), sv(&base64::engine::general_purpose::STANDARD.encode(&b)));
            files.push(Value::Object(o));
        }
    }
    let mut out = Map::new();
    out.insert("version".into(), Value::from(1));
    out.insert("files".into(), Value::Array(files));
    out.insert("bytes".into(), Value::from(bytes));
    Ok(Value::Object(out))
}

/// `mode`: None = the JS default 'merge' (keep files that exist); anything else but "merge" replaces.
pub fn apply(root: &Path, input: &Value, mode: Option<&str>, msgs: &Msgs) -> Result<Value, String> {
    let files = match (g(input, "version").and_then(|v| v.as_f64()), g(input, "files").and_then(|f| f.as_array())) {
        (Some(v), Some(f)) if v == 1.0 && f.len() <= 5000 => f,
        _ => return Err(m(msgs, "en103.main.finbundle.format")),
    };
    let merge = mode.map_or(true, |m| m == "merge");
    let (mut bytes, mut seen, mut prepared) = (0usize, std::collections::HashSet::new(), Vec::new());
    for f in files {
        let path = g(f, "path").and_then(|p| p.as_str()).filter(|p| valid(p));
        let data = g(f, "data").and_then(|d| d.as_str());
        let sha = g(f, "sha256").and_then(|s| s.as_str()).filter(|s| s.len() == 64 && s.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f')));
        let (Some(path), Some(data), Some(sha)) = (path, data, sha) else { return Err(m(msgs, "en103.main.finbundle.entry")) };
        if !seen.insert(path.to_string()) {
            return Err(m(msgs, "en103.main.finbundle.entry"));
        }
        let b = lenient_b64(data);
        bytes += b.len();
        if bytes > MAX || hash(&b) != sha {
            return Err(m(msgs, "en103.main.finbundle.integrity"));
        }
        let mut raw = Vec::new();
        let unpacked = flate2::read::MultiGzDecoder::new(&b[..]).take(32 * 1024 * 1024 + 1).read_to_end(&mut raw).is_ok() && raw.len() <= 32 * 1024 * 1024;
        let v: Value = match unpacked.then(|| serde_json::from_slice(&raw).ok()).flatten() {
            Some(v) => v,
            None => return Err(m(msgs, "en103.main.finbundle.corrupt")),
        };
        let ok = g(&v, "version").and_then(|x| x.as_f64()) == Some(1.0) && g(&v, "data").map_or(false, |d| truthy(Some(d)) && (d.is_object() || d.is_array() || d.is_null()));
        if !ok {
            return Err(m(msgs, "en103.main.finbundle.cache"));
        }
        prepared.push((path.to_string(), b));
    }
    let mut applied = 0;
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    for (name, b) in &prepared {
        let target = root.join(name);
        std::fs::create_dir_all(target.parent().unwrap()).map_err(|e| e.to_string())?;
        for p in [Some(target.as_path()), target.parent()].into_iter().flatten() {
            match std::fs::symlink_metadata(p) {
                Ok(md) if md.file_type().is_symlink() => return Err(m(msgs, "en103.main.finbundle.path")),
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.to_string()),
                _ => {}
            }
        }
        if merge && target.exists() {
            continue;
        }
        let tmp = format!("{}.import-{}-{}", target.display(), std::process::id(), N.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
        std::fs::write(&tmp, b).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, &target).map_err(|e| e.to_string())?;
        applied += 1;
    }
    let mut out = Map::new();
    out.insert("files".into(), Value::from(applied));
    out.insert("bytes".into(), Value::from(bytes));
    Ok(Value::Object(out))
}

pub fn msgs(json: &str) -> Msgs {
    msgs_from(json)
}
