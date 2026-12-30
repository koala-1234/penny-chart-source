//! Port of `attach-unzip.cjs`: `unzip(buf, dir)` / `entries(buf)` for .zip attachments sent to the AI (agent-bridge
//! calls it; no channels). Plain ZIP only (stored/deflate, no encryption, no zip64), same limits, same name cleaning,
//! same Node Buffer range errors for truncated archives.
//! Difference: a corrupt deflate stream reports flate2's text instead of zlib's (e.g. "invalid block type");
//! a truncated one reports "unexpected end of file" like Node.
use super::main_locale::t;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

pub const LIMIT_ENTRIES: usize = 300;
pub const LIMIT_TOTAL: u64 = 200 * 1024 * 1024;
pub const LIMIT_FILE: u64 = 50 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct Entry {
    pub name: String,
    pub flags: u16,
    pub method: u16,
    pub csize: u32,
    pub usize: u32,
    pub local: u32,
}

fn sep(n: i64) -> String {
    // Node's addNumericalSeparator for |n| > 2**32
    if n.unsigned_abs() <= 1 << 32 {
        return n.to_string();
    }
    let s = n.unsigned_abs().to_string();
    let mut out = String::new();
    let b = s.as_bytes();
    let mut i = b.len();
    let mut parts = vec![];
    while i > 3 {
        parts.push(&s[i - 3..i]);
        i -= 3;
    }
    parts.push(&s[..i]);
    parts.reverse();
    if n < 0 {
        out.push('-');
    }
    out.push_str(&parts.join("_"));
    out
}
fn check(buf: &[u8], off: usize, w: usize) -> Result<(), String> {
    if off + w <= buf.len() {
        return Ok(());
    }
    let max = buf.len() as i64 - w as i64;
    if max < 0 {
        return Err("Attempt to access memory outside buffer bounds".into());
    }
    Err(format!("The value of \"offset\" is out of range. It must be >= 0 and <= {max}. Received {}", sep(off as i64)))
}
fn u32le(buf: &[u8], off: usize) -> Result<u32, String> {
    check(buf, off, 4)?;
    Ok(u32::from_le_bytes(buf[off..off + 4].try_into().unwrap()))
}
fn u16le(buf: &[u8], off: usize) -> Result<u16, String> {
    check(buf, off, 2)?;
    Ok(u16::from_le_bytes(buf[off..off + 2].try_into().unwrap()))
}
fn slice(buf: &[u8], a: usize, b: usize) -> &[u8] {
    let a = a.min(buf.len());
    &buf[a..b.min(buf.len()).max(a)]
}

/// `entries(buf)`
pub fn entries(buf: &[u8]) -> Result<Vec<Entry>, String> {
    let mut eocd = None;
    if buf.len() >= 22 {
        let lo = buf.len().saturating_sub(65557);
        let mut i = buf.len() - 22;
        loop {
            if u32le(buf, i)? == 0x06054b50 {
                eocd = Some(i);
                break;
            }
            if i == lo {
                break;
            }
            i -= 1;
        }
    }
    let Some(eocd) = eocd else { return Err(t("en103.main.unzip.bad", &[])) };
    let count = u16le(buf, eocd + 10)?;
    let start = u32le(buf, eocd + 16)?;
    if count == 0xffff || start == 0xffffffff {
        return Err(t("en103.main.unzip.zip64", &[]));
    }
    let mut out = vec![];
    let mut p = start as usize;
    for _ in 0..count {
        if u32le(buf, p)? != 0x02014b50 {
            return Err(t("en103.main.unzip.list", &[]));
        }
        let flags = u16le(buf, p + 8)?;
        let method = u16le(buf, p + 10)?;
        let csize = u32le(buf, p + 20)?;
        let usize_ = u32le(buf, p + 24)?;
        let nlen = u16le(buf, p + 28)? as usize;
        let elen = u16le(buf, p + 30)? as usize;
        let clen = u16le(buf, p + 32)? as usize;
        let local = u32le(buf, p + 42)?;
        let raw = slice(buf, p + 46, p + 46 + nlen);
        let name = if flags & 0x800 != 0 { String::from_utf8_lossy(raw).into_owned() } else { raw.iter().map(|&b| b as char).collect() };
        out.push(Entry { name, flags, method, csize, usize: usize_, local });
        p += 46 + nlen + elen + clen;
    }
    Ok(out)
}

/// `clean(name)`
pub fn clean(name: &str) -> String {
    name.replace('\\', "/")
        .split('/')
        .filter(|s| !s.is_empty() && *s != "." && *s != "..")
        .map(|s| s.chars().map(|c| if ":*?\"<>|".contains(c) || (c as u32) < 0x20 { '_' } else { c }).collect::<String>())
        .collect::<Vec<_>>()
        .join("/")
}

fn inflate_raw(raw: &[u8]) -> Result<Vec<u8>, String> {
    use flate2::{Decompress, FlushDecompress, Status};
    let mut d = Decompress::new(false);
    let mut out: Vec<u8> = Vec::with_capacity(raw.len() * 2 + 64);
    loop {
        if out.len() == out.capacity() {
            out.reserve(out.len().max(64 * 1024));
        }
        let (before_in, before_out) = (d.total_in(), d.total_out());
        let st = d.decompress_vec(&raw[d.total_in() as usize..], &mut out, FlushDecompress::Finish).map_err(|e| e.to_string())?;
        if out.len() as u64 > LIMIT_FILE {
            return Err(format!("Cannot create a Buffer larger than {LIMIT_FILE} bytes"));
        }
        if st == Status::StreamEnd {
            return Ok(out);
        }
        if d.total_in() == before_in && d.total_out() == before_out {
            return Err("unexpected end of file".into());
        }
    }
}

/// `path.resolve(p)` lexically (Windows: case kept, `.`/`..` folded).
fn resolve(p: &Path) -> PathBuf {
    let abs = if p.is_absolute() { p.to_path_buf() } else { std::env::current_dir().unwrap_or_default().join(p) };
    let mut out = PathBuf::new();
    for c in abs.components() {
        match c {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            c => out.push(c),
        }
    }
    out
}

/// `unzip(buf, dir)` -> `[{file, name}]`
/// One file of the zip, in memory (office_text.rs), with the same limits and errors as `unzip`.
pub fn read_entry(buf: &[u8], e: &Entry) -> Result<Vec<u8>, String> {
    if e.flags & 1 != 0 {
        return Err(t("en103.main.unzip.password", &[]));
    }
    if e.usize as u64 > LIMIT_FILE {
        return Err(t("en103.main.unzip.fileBig", &[]));
    }
    if u32le(buf, e.local as usize)? != 0x04034b50 {
        return Err(t("en103.main.unzip.damaged", &[]));
    }
    let at = e.local as usize + 30 + u16le(buf, e.local as usize + 26)? as usize + u16le(buf, e.local as usize + 28)? as usize;
    let raw = slice(buf, at, at + e.csize as usize);
    match e.method {
        0 => Ok(raw.to_vec()),
        8 => inflate_raw(raw),
        _ => Err(t("en103.main.unzip.method", &[("name", e.name.clone())])),
    }
}
pub fn unzip(buf: &[u8], dir: &Path) -> Result<Vec<Value>, String> {
    let list: Vec<Entry> = entries(buf)?
        .into_iter()
        .filter(|e| !e.name.ends_with('/') && !(e.name.starts_with("__MACOSX/") || e.name.contains("/__MACOSX/")))
        .collect();
    if list.len() > LIMIT_ENTRIES {
        return Err(t("en103.main.unzip.tooMany", &[("max", LIMIT_ENTRIES.to_string())]));
    }
    let mut total: u64 = 0;
    let mut out = vec![];
    let root = resolve(dir);
    let root_s = format!("{}{}", root.to_string_lossy().trim_end_matches(std::path::MAIN_SEPARATOR), std::path::MAIN_SEPARATOR);
    for e in &list {
        if e.flags & 1 != 0 {
            return Err(t("en103.main.unzip.password", &[]));
        }
        if e.usize as u64 > LIMIT_FILE || {
            total += e.usize as u64;
            total > LIMIT_TOTAL
        } {
            return Err(t("en103.main.unzip.fileBig", &[]));
        }
        if u32le(buf, e.local as usize)? != 0x04034b50 {
            return Err(t("en103.main.unzip.damaged", &[]));
        }
        let at = e.local as usize + 30 + u16le(buf, e.local as usize + 26)? as usize + u16le(buf, e.local as usize + 28)? as usize;
        let raw = slice(buf, at, at + e.csize as usize);
        let data = match e.method {
            0 => raw.to_vec(),
            8 => inflate_raw(raw)?,
            _ => return Err(t("en103.main.unzip.method", &[("name", e.name.clone())])),
        };
        let rel = clean(&e.name);
        if rel.is_empty() {
            continue;
        }
        let mut file = dir.to_path_buf();
        for s in rel.split('/') {
            file.push(s);
        }
        if !resolve(&file).to_string_lossy().starts_with(&root_s) {
            continue;
        }
        if let Some(p) = file.parent() {
            std::fs::create_dir_all(p).map_err(|e| e.to_string())?;
        }
        std::fs::write(&file, &data).map_err(|e| e.to_string())?;
        out.push(json!({"file": file.to_string_lossy(), "name": rel}));
    }
    Ok(out)
}

pub fn register(r: &mut crate::ipc::Router, ctx: &std::sync::Arc<crate::ipc::Ctx>) {
    if !super::ui_common::harness(ctx) {
        return;
    }
    r.handle("__s10ui:unzip", |c| async move {
        let buf = crate::ipc::get_bytes(c.arg(0)).unwrap_or_default();
        let r = match c.arg(1).as_str() {
            Some(dir) => unzip(&buf, Path::new(dir)).map(Value::Array),
            None => entries(&buf).map(|l| {
                Value::Array(l.into_iter().map(|e| json!({"name": e.name, "flags": e.flags, "method": e.method, "csize": e.csize, "usize": e.usize, "local": e.local})).collect())
            }),
        };
        Ok(super::ui_common::envelope(r))
    });
}
