//! Since 4.0.7 a full backup starts with `OAEX2`: the same layout with a stronger key (scrypt N=131072) and a password of at
//! least 10 characters. `OAEX1` files (N=16384, 8 characters) of older versions are still read.
//!
//! Port of `transfer.cjs`: whole-app export/import (`.oaexport`: `OAEX1` + salt(16) + iv(12) + aes-256-gcm(gzip(NDJSON
//! records)) + tag(16), key = scrypt(password, salt, N=16384, r=8, p=1)) and chart-data export/import (`.penny-data`:
//! `PCDT1` + gzip(NDJSON), no encryption). Channels `transfer:export`, `transfer:import`, `transfer:charts-export`,
//! `transfer:charts-import`; event `transfer:progress` (at most every 150 ms, first one at once).
//!
//! Same record stream as the JS (manifest / file / start / chunk(64 KiB, base64) / end / complete lines, JSON.stringify
//! bytes, same order), same header, same GCM (streamed: CTR + GHASH, identical to Node's cipher for the same key/iv),
//! same import rules (manifest check, duplicate / overlap / chunk / end checks, credential sanitizing, live orders and AI
//! trading switched off, the old secrets kept from the current files, staging folder `openalgo-import-XXXXXX` and the
//! backup folder `openalgo-before-import-XXXXXX` next to the userData folder, rollback on a failed commit).
//!
//! Known differences:
//! - gzip bytes: flate2 (zlib-rs) level 1 instead of Node's zlib. Every archive reads back on both sides (the contract
//!   test imports JS archives in Rust and Rust archives in JS); the compressed (and so encrypted) bytes differ.
//! - mkdtemp suffixes come from the OS random source (Node: libuv), the returned `backup` path differs per run anyway.
//! - OS error texts (ENOENT ...) are Rust's.
//! - Host hooks: `set_stop_background` (`app.openalgoStopBackground`, STAGE10-TODO(main/background)); the page's
//!   `desktopUI.suspendPersistence/resumePersistence` and localStorage export run through `sync_common::execute_js`.
use super::main_locale::l;
use super::prefs_common::{show, Dialog, Kind};
use super::sec_common::{b64, num, random_bytes, stringify};
use super::sync_common::{self as sc, random_uuid, BoxFut};
use crate::ipc::{Ctx, Router};
use crate::jsutil::len16;
use serde_json::{json, Map, Value};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

type R<T> = Result<T, String>;

const FINANCIAL_ROOTS: [&str; 3] = ["sec-data-v1", "fmp-data-v1", "financial-data-v1"];
const CONFIG: [&str; 20] = [
    "sec-settings.json", "fmp-settings.json", "financial-settings.json", "presentation-settings.json", "market-widget-cache.json", "settings.json", "broker-settings.json",
    "alpaca.json", "ai-settings.json", "grok-settings.json", "grok-connection.json", "discord-settings.json", "app-preferences.json", "watchlist.json", "desktop-layout.json",
    "detached-workspaces.json", "download-selection.json", "history-download.json", "alpaca-backfill.json", "session-calendar.json",
];
const ROOTS: [&str; 3] = ["chart-history-v1", "crypto-history", "broker-history"];

fn first(name: &str) -> &str {
    name.split('/').next().unwrap_or("")
}
fn macro_name(name: &str) -> bool {
    name.strip_prefix("macro-").and_then(|r| r.strip_suffix(".json")).is_some_and(|m| !m.is_empty() && m.bytes().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit()))
}
fn permitted(name: &str) -> bool {
    CONFIG.contains(&name) || macro_name(name) || ROOTS.contains(&first(name)) || FINANCIAL_ROOTS.contains(&first(name)) || name == "browser-settings.json"
}

/// `validateName(name)`
pub fn validate_name(name: Option<&Value>) -> R<String> {
    let Some(Value::String(n)) = name else { return Err("Invalid archive path".into()) };
    if len16(n) > 240 || n.contains('\\') || n.split('/').any(|s| s.is_empty() || s == "." || s == "..") || !permitted(n) || n.chars().any(|c| c == ':' || (c as u32) < 0x20) {
        return Err("Invalid archive path".into());
    }
    Ok(n.clone())
}

/// Node's fs error text for the common codes (`ENOENT: no such file or directory, open '<path>'`); others: Rust's text.
fn node_err(e: &std::io::Error, syscall: &str, p: &Path) -> String {
    use std::io::ErrorKind as K;
    let head = match e.kind() {
        K::NotFound => "ENOENT: no such file or directory".to_string(),
        K::AlreadyExists => "EEXIST: file already exists".to_string(),
        K::PermissionDenied => "EPERM: operation not permitted".to_string(),
        _ => e.to_string(),
    };
    format!("{head}, {syscall} '{}'", p.display())
}

fn read_dir_sorted(p: &Path) -> R<Vec<(String, std::fs::FileType)>> {
    let rd = std::fs::read_dir(p).map_err(|e| node_err(&e, "scandir", &p))?;
    Ok(rd.flatten().filter_map(|e| Some((e.file_name().to_string_lossy().into_owned(), e.file_type().ok()?))).collect())
}

/// `files(root, includeData)`
fn files(root: &Path, include_data: bool) -> R<Vec<String>> {
    fn descend(root: &Path, folder: &str, out: &mut Vec<String>) -> R<()> {
        for (n, ft) in read_dir_sorted(&root.join(folder.replace('/', "\\")))? {
            let name = format!("{folder}/{n}");
            if ft.is_dir() {
                descend(root, &name, out)?;
            } else if ft.is_file() && !(name.ends_with(".tmp") || name.ends_with("LOCK")) {
                out.push(name);
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    for (n, ft) in read_dir_sorted(root)? {
        if ft.is_file() && permitted(&n) {
            out.push(n.clone());
        }
        if include_data && ft.is_dir() && (ROOTS.contains(&n.as_str()) || FINANCIAL_ROOTS.contains(&n.as_str())) {
            descend(root, &n, &mut out)?;
        }
    }
    Ok(out)
}

fn same_dir(a: &Path, b: &Path) -> bool {
    std::path::absolute(a).ok() == std::path::absolute(b).ok()
}

/// `transferFiles(root, includeData, historyRoot)`
fn transfer_files(root: &Path, include_data: bool, history: Option<&Path>) -> R<Vec<String>> {
    let external = history.filter(|h| !same_dir(root, h));
    let mut out: Vec<String> = files(root, include_data)?.into_iter().filter(|n| !(external.is_some() && n.starts_with("chart-history-v1/"))).collect();
    if let (Some(h), true) = (external, include_data) {
        out.extend(files(h, true)?.into_iter().filter(|n| n.starts_with("chart-history-v1/")));
    }
    Ok(out)
}

fn archive_root<'a>(root: &'a Path, history: Option<&'a Path>, name: &str) -> &'a Path {
    match history {
        Some(h) if name.starts_with("chart-history-v1/") => h,
        _ => root,
    }
}

fn join(root: &Path, name: &str) -> PathBuf {
    let mut p = root.to_path_buf();
    for s in name.split('/') {
        p.push(s);
    }
    p
}

/// Shortest password of a new backup; reading accepts 8, what older versions asked for.
pub const NEW_PASSWORD: usize = 10;

/// `keyFor(password, salt, strong)`: strong = OAEX2
pub fn key_for(password: Option<&Value>, salt: &[u8], strong: bool) -> R<Vec<u8>> {
    let Some(Value::String(pw)) = password.filter(|p| matches!(p, Value::String(s) if (8..=1024).contains(&len16(s)))) else {
        return Err(l("ui.19a7ae3e4875"));
    };
    let mut out = vec![0u8; 32];
    let params = scrypt::Params::new(if strong { 17 } else { 14 }, 8, 1, 32).map_err(|e| e.to_string())?;
    scrypt::scrypt(pw.as_bytes(), salt, &params, &mut out).map_err(|e| e.to_string())?;
    Ok(out)
}

fn new_password(password: Option<&Value>) -> R<()> {
    match password {
        Some(Value::String(s)) if (NEW_PASSWORD..=1024).contains(&len16(s)) => Ok(()),
        _ => Err(l("transfer.passwordNew")),
    }
}

// ---------------------------------------------------------------- streaming aes-256-gcm

struct Gcm {
    aes: aes::Aes256,
    ctr: [u8; 16],
    ks: [u8; 16],
    ks_pos: usize,
    gh: ghash::GHash,
    pend: Vec<u8>,
    len: u64,
    j0: [u8; 16],
}

impl Gcm {
    fn new(key: &[u8], iv: &[u8]) -> Self {
        use aes::cipher::{BlockEncrypt, KeyInit};
        let aes = aes::Aes256::new_from_slice(key).expect("key");
        let mut h = aes::Block::default();
        aes.encrypt_block(&mut h);
        let gh = ghash::GHash::new(&h);
        let mut j0 = [0u8; 16];
        j0[..12].copy_from_slice(iv);
        j0[15] = 1;
        let mut ctr = j0;
        ctr[15] = 2;
        Gcm { aes, ctr, ks: [0; 16], ks_pos: 16, gh, pend: Vec::new(), len: 0, j0 }
    }
    fn keystream(&mut self, data: &mut [u8]) {
        use aes::cipher::BlockEncrypt;
        for b in data.iter_mut() {
            if self.ks_pos == 16 {
                let mut blk = aes::Block::clone_from_slice(&self.ctr);
                self.aes.encrypt_block(&mut blk);
                self.ks.copy_from_slice(&blk);
                self.ks_pos = 0;
                let c = u32::from_be_bytes(self.ctr[12..16].try_into().unwrap()).wrapping_add(1);
                self.ctr[12..16].copy_from_slice(&c.to_be_bytes());
            }
            *b ^= self.ks[self.ks_pos];
            self.ks_pos += 1;
        }
    }
    fn hash(&mut self, cipher: &[u8]) {
        use ghash::universal_hash::UniversalHash as _;
        self.len += cipher.len() as u64;
        self.pend.extend_from_slice(cipher);
        let full = self.pend.len() / 16 * 16;
        if full > 0 {
            let blocks: Vec<ghash::Block> = self.pend[..full].chunks(16).map(ghash::Block::clone_from_slice).collect();
            self.gh.update(&blocks);
            self.pend.drain(..full);
        }
    }
    fn encrypt(&mut self, data: &mut [u8]) {
        self.keystream(data);
        self.hash(data);
    }
    fn decrypt(&mut self, data: &mut [u8]) {
        self.hash(data);
        self.keystream(data);
    }
    fn tag(mut self) -> [u8; 16] {
        use aes::cipher::BlockEncrypt;
        use ghash::universal_hash::UniversalHash as _;
        if !self.pend.is_empty() {
            let p = std::mem::take(&mut self.pend);
            self.gh.update_padded(&p);
        }
        let mut lens = [0u8; 16];
        lens[8..].copy_from_slice(&(self.len * 8).to_be_bytes());
        self.gh.update(&[ghash::Block::clone_from_slice(&lens)]);
        let s = self.gh.finalize();
        let mut e = aes::Block::clone_from_slice(&self.j0);
        self.aes.encrypt_block(&mut e);
        let mut t = [0u8; 16];
        for i in 0..16 {
            t[i] = s[i] ^ e[i];
        }
        t
    }
}

struct Sink {
    f: std::fs::File,
    gcm: Option<Gcm>,
}
impl Write for Sink {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        match &mut self.gcm {
            Some(g) => {
                let mut v = b.to_vec();
                g.encrypt(&mut v);
                self.f.write_all(&v)?;
            }
            None => self.f.write_all(b)?,
        }
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.f.flush()
    }
}

struct Source {
    f: std::io::Take<std::fs::File>,
    gcm: Option<Gcm>,
}
impl Read for Source {
    fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
        let n = self.f.read(b)?;
        if let Some(g) = &mut self.gcm {
            g.decrypt(&mut b[..n]);
        }
        Ok(n)
    }
}

// ---------------------------------------------------------------- export / import

pub struct Progress<'a> {
    pub f: &'a mut dyn FnMut(Value),
}

pub struct ExportOpts<'a> {
    pub root: PathBuf,
    pub history_root: Option<PathBuf>,
    pub destination: PathBuf,
    pub password: Option<Value>,
    pub include_data: bool,
    pub browser: Value,
    pub scope: &'a str,
    /// `new Date().toISOString()` for the manifest
    pub created_at: String,
}

/// `exportArchive({...})` -> {files, bytes}
pub fn export_archive(o: ExportOpts, progress: &mut dyn FnMut(Value)) -> R<Value> {
    let (charts, financial) = (o.scope == "charts", o.scope == "financial");
    let plain = charts || financial;
    let roots: &[&str] = if financial { &FINANCIAL_ROOTS } else { &ROOTS };
    if !plain {
        new_password(o.password.as_ref())?;
    }
    let salt = random_bytes(16);
    let iv = random_bytes(12);
    let gcm = if plain { None } else { Some(Gcm::new(&key_for(o.password.as_ref(), &salt, true)?, &iv)) };
    let partial = PathBuf::from(format!("{}.partial-{}", o.destination.display(), random_uuid()));
    let header: Vec<u8> = if plain { (if financial { b"PCFN1".to_vec() } else { b"PCDT1".to_vec() }) } else { [b"OAEX2".to_vec(), salt.clone(), iv.clone()].concat() };
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(&partial).map_err(|e| node_err(&e, "open", &partial))?;
    f.write_all(&header).map_err(|e| e.to_string())?;
    let r = (|| -> R<Value> {
        let mut gz = flate2::write::GzEncoder::new(Sink { f, gcm }, flate2::Compression::new(1));
        let mut line = |v: Value| -> R<()> {
            let mut s = stringify(&v);
            s.push('\n');
            gz.write_all(s.as_bytes()).map_err(|e| e.to_string())
        };
        line(json!({"type": "manifest", "version": 1, "createdAt": o.created_at, "includeSecrets": false, "scope": o.scope}))?;
        if !plain {
            line(json!({"type": "file", "path": "browser-settings.json", "json": super::credential_policy::sanitize(&o.browser, "")}))?;
        }
        let (mut done, mut bytes) = (0u64, 0u64);
        let hr = o.history_root.as_deref();
        for name in transfer_files(&o.root, plain || o.include_data, hr)? {
            if plain && !roots.contains(&first(&name)) {
                continue;
            }
            validate_name(Some(&json!(name)))?;
            let absolute = join(archive_root(&o.root, hr, &name), &name);
            if CONFIG.contains(&name.as_str()) || name.starts_with("macro-") {
                let text = std::fs::read(&absolute).map_err(|e| node_err(&e, "open", &absolute))?;
                let text = String::from_utf8_lossy(&text).into_owned();
                if len16(&text) > 16 * 1024 * 1024 {
                    return Err("Settings file too large".into());
                }
                let v: Value = serde_json::from_str(&text).map_err(|_| super::market_common::json_parse_error(&text))?;
                line(json!({"type": "file", "path": name, "json": super::credential_policy::sanitize(&v, "")}))?;
                bytes += text.len() as u64;
            } else {
                // packed daily months leave as the month files every edition reads, right before their index
                let base = name.rsplit('/').next().unwrap_or("");
                if name.contains("chart-history-v1/") && penny_core::history_store::is_pack(base) {
                    continue;
                }
                if name.contains("chart-history-v1/") && base == "index.json" {
                    let folder = absolute.parent().unwrap_or(&absolute);
                    if let Some((index, months)) = penny_core::history_store::unpacked(folder).map_err(|e| format!("{name}: {e}"))? {
                        let parent = &name[..name.len() - base.len()];
                        for (path, data) in months.into_iter().map(|(f, b)| (format!("{parent}{f}"), b)).chain([(name.clone(), index.into_bytes())]) {
                            line(json!({"type": "start", "path": path}))?;
                            for part in data.chunks(65536) {
                                line(json!({"type": "chunk", "path": path, "data": b64(part)}))?;
                            }
                            line(json!({"type": "end", "path": path}))?;
                            bytes += data.len() as u64;
                            done += 1;
                        }
                        progress(json!({"operation": "export", "files": done, "bytes": bytes, "current": name}));
                        continue;
                    }
                }
                // the background collection replaces bar files meanwhile: wait for the new one, leave out a file that is gone
                let mut fr = std::fs::File::open(&absolute);
                for _ in 0..5 {
                    if !fr.as_ref().is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(100));
                    fr = std::fs::File::open(&absolute);
                }
                let mut fr = match fr {
                    Ok(f) => f,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(e) => return Err(node_err(&e, "open", &absolute)),
                };
                line(json!({"type": "start", "path": name}))?;
                let mut buf = vec![0u8; 65536];
                loop {
                    // fs.createReadStream: 64 KiB reads (full reads on local files)
                    let mut got = 0;
                    while got < buf.len() {
                        let n = fr.read(&mut buf[got..]).map_err(|e| e.to_string())?;
                        if n == 0 {
                            break;
                        }
                        got += n;
                    }
                    if got == 0 {
                        break;
                    }
                    line(json!({"type": "chunk", "path": name, "data": b64(&buf[..got])}))?;
                    bytes += got as u64;
                    progress(json!({"operation": "export", "files": done, "bytes": bytes, "current": name}));
                    if got < buf.len() {
                        break;
                    }
                }
                line(json!({"type": "end", "path": name}))?;
            }
            done += 1;
            progress(json!({"operation": "export", "files": done, "bytes": bytes, "current": name}));
        }
        line(json!({"type": "complete", "files": done, "bytes": bytes}))?;
        let sink = gz.finish().map_err(|e| e.to_string())?;
        let mut f = sink.f;
        if let Some(g) = sink.gcm {
            f.write_all(&g.tag()).map_err(|e| e.to_string())?;
        }
        f.flush().map_err(|e| e.to_string())?;
        drop(f);
        std::fs::rename(&partial, &o.destination).map_err(|e| e.to_string())?;
        Ok(json!({"files": done, "bytes": bytes}))
    })();
    if r.is_err() {
        let _ = std::fs::remove_file(&partial);
    }
    r
}

/// `fs.mkdtemp(prefix)`
fn mkdtemp(prefix: &Path) -> R<PathBuf> {
    const CH: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    for _ in 0..100 {
        let mut b = [0u8; 6];
        getrandom::getrandom(&mut b).map_err(|e| e.to_string())?;
        let s: String = b.iter().map(|x| CH[*x as usize % CH.len()] as char).collect();
        let p = PathBuf::from(format!("{}{s}", prefix.display()));
        match std::fs::create_dir(&p) {
            Ok(()) => return Ok(p),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("{e}, mkdtemp '{}XXXXXX'", prefix.display())),
        }
    }
    Err("mkdtemp failed".into())
}

/// `fs.statfs(dir)`: bavail * bsize
fn free_bytes(dir: &Path) -> u64 {
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        extern "system" {
            fn GetDiskFreeSpaceExW(dir: *const u16, avail: *mut u64, total: *mut u64, free: *mut u64) -> i32;
        }
        use std::os::windows::ffi::OsStrExt as _;
        let w: Vec<u16> = dir.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        let (mut a, mut t, mut f) = (0u64, 0u64, 0u64);
        if unsafe { GetDiskFreeSpaceExW(w.as_ptr(), &mut a, &mut t, &mut f) } != 0 {
            return f;
        }
    }
    let _ = dir;
    u64::MAX
}

enum Fail {
    Msg(String),
    /// decrypt / gunzip / JSON errors: the JS shows L("ui.bc2400b7a8c9")
    Corrupt,
}
impl From<String> for Fail {
    fn from(s: String) -> Self {
        Fail::Msg(s)
    }
}

pub struct ImportOpts<'a> {
    pub root: PathBuf,
    pub history_root: Option<PathBuf>,
    pub source: PathBuf,
    pub password: Option<Value>,
    pub scope: &'a str,
    pub before_commit: Option<&'a mut dyn FnMut()>,
}

/// `importArchive({...})` -> {files, bytes, browser, backup}
pub fn import_archive(mut o: ImportOpts, progress: &mut dyn FnMut(Value)) -> R<Value> {
    let (charts, financial) = (o.scope == "charts", o.scope == "financial");
    let plain = charts || financial;
    let roots: &[&str] = if financial { &FINANCIAL_ROOTS } else { &ROOTS };
    let mut file = std::fs::File::open(&o.source).map_err(|e| node_err(&e, "open", &o.source))?;
    let size = file.metadata().map_err(|e| e.to_string())?.len();
    if size < if plain { 6 } else { 49 } {
        return Err(l("ui.400ab46518b5"));
    }
    let mut head = vec![0u8; if plain { 5 } else { 33 }];
    file.read_exact(&mut head).map_err(|e| e.to_string())?;
    let mut tag = [0u8; 16];
    if !plain {
        use std::io::Seek as _;
        file.seek(std::io::SeekFrom::Start(size - 16)).map_err(|e| e.to_string())?;
        file.read_exact(&mut tag).map_err(|e| e.to_string())?;
    }
    let magic: &[u8] = if plain { if financial { b"PCFN1" } else { b"PCDT1" } } else { b"OAEX1" };
    let strong = !plain && head[..5] == *b"OAEX2";
    if &head[..5] != magic && !strong {
        return Err(if charts { l("ui.50515c4ddcb4") } else { l("ui.8dbb73c424ce") });
    }
    let gcm = if plain { None } else { Some(Gcm::new(&key_for(o.password.as_ref(), &head[5..21], strong)?, &head[21..33])) };
    let parent = o.root.parent().map(Path::to_path_buf).unwrap_or(o.root.clone());
    let stage = mkdtemp(&parent.join("openalgo-import-"))?;
    let max_bytes = free_bytes(&parent).saturating_sub(512 * 1024 * 1024);
    let r = import_inner(&mut o, plain, roots, file, size, gcm, tag, &stage, max_bytes, progress);
    let _ = std::fs::remove_dir_all(&stage);
    r.map_err(|e| match e {
        Fail::Corrupt => l("ui.bc2400b7a8c9"),
        Fail::Msg(m) if m.contains("authenticate") => l("ui.bc2400b7a8c9"),
        Fail::Msg(m) => m,
    })
}

#[allow(clippy::too_many_arguments)]
fn import_inner(o: &mut ImportOpts, plain: bool, roots: &[&str], mut file: std::fs::File, size: u64, gcm: Option<Gcm>, tag: [u8; 16], stage: &Path, max_bytes: u64, progress: &mut dyn FnMut(Value)) -> Result<Value, Fail> {
    use std::io::Seek as _;
    let start = if plain { 5 } else { 33 };
    let end = if plain { size } else { size - 16 };
    file.seek(std::io::SeekFrom::Start(start)).map_err(|e| e.to_string())?;
    let mut src = Source { f: file.take(end - start), gcm };
    let mut gz = flate2::read::MultiGzDecoder::new(&mut src);
    let mut entries: Vec<String> = Vec::new();
    let mut seen: std::collections::HashSet<String> = Default::default();   // the same paths: a list of 400,000 is too long to walk for every file
    let mut current: Option<String> = None;
    let mut handle: Option<std::fs::File> = None;
    let (mut manifest, mut complete) = (false, false);
    let mut browser = json!({});
    let (mut bytes, mut done) = (0u64, 0u64);
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = vec![0u8; 65536];
    let mut eof = false;
    loop {
        // next line
        let line = loop {
            if let Some(i) = buf.iter().position(|&b| b == b'\n') {
                let mut l: Vec<u8> = buf.drain(..=i).collect();
                l.pop();
                if l.last() == Some(&b'\r') {
                    l.pop();
                }
                break Some(l);
            }
            if eof {
                if buf.is_empty() {
                    break None;
                }
                break Some(std::mem::take(&mut buf));
            }
            match gz.read(&mut chunk) {
                Ok(0) => eof = true,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                Err(_) => return Err(Fail::Corrupt),
            }
            if buf.len() > 25 * 1024 * 1024 * 4 {
                return Err(Fail::Msg("Archive record too large".into()));
            }
        };
        let Some(line) = line else { break };
        let line = String::from_utf8_lossy(&line).into_owned();
        if len16(&line) > 24 * 1024 * 1024 {
            return Err(Fail::Msg("Archive record too large".into()));
        }
        let r: Value = serde_json::from_str(&line).map_err(|_| Fail::Corrupt)?;
        let ty = r.get("type").and_then(Value::as_str).unwrap_or("");
        if !manifest {
            if r.is_null() {
                return Err(Fail::Msg("Cannot read properties of null (reading 'type')".into()));
            }
            if ty != "manifest" || r.get("version").and_then(Value::as_f64) != Some(1.0) || (plain && r.get("scope").and_then(Value::as_str) != Some(o.scope)) {
                return Err(Fail::Msg("Invalid manifest".into()));
            }
            manifest = true;
            continue;
        }
        if complete {
            return Err(Fail::Msg("Unexpected trailing records".into()));
        }
        if r.is_null() {
            return Err(Fail::Msg("Cannot read properties of null (reading 'type')".into()));
        }
        if ty == "complete" {
            if current.is_some() {
                return Err(Fail::Msg("Incomplete file".into()));
            }
            complete = true;
            continue;
        }
        let name = validate_name(r.get("path"))?;
        if plain && !roots.contains(&first(&name)) {
            return Err(Fail::Msg(l("ui.fbde310a4b70")));
        }
        let absolute = join(stage, &name);
        if ty == "file" || ty == "start" {
            if current.is_some() || !seen.insert(name.clone()) {
                return Err(Fail::Msg("Duplicate or overlapping archive entry".into()));
            }
            entries.push(name.clone());
            if let Some(d) = absolute.parent() {
                std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
            }
            if ty == "file" {
                let mut value = super::credential_policy::sanitize(r.get("json").unwrap_or(&Value::Null), "");
                if let Value::Object(m) = &mut value {
                    if name == "settings.json" {
                        m.insert("liveOrdersEnabled".into(), json!(false));
                    }
                    if name == "ai-settings.json" {
                        m.insert("aiTradingEnabled".into(), json!(false));
                    }
                }
                if name == "browser-settings.json" {
                    browser = value;
                    continue;
                }
                std::fs::write(&absolute, stringify(&value)).map_err(|e| e.to_string())?;
                done += 1;
            } else {
                current = Some(name.clone());
                handle = Some(std::fs::OpenOptions::new().write(true).create_new(true).open(&absolute).map_err(|e| node_err(&e, "open", &absolute))?);
            }
        } else if ty == "chunk" {
            let data = r.get("data").and_then(Value::as_str);
            if current.as_deref() != Some(name.as_str()) || !data.is_some_and(|d| len16(d) <= 90000) {
                return Err(Fail::Msg("Invalid archive chunk".into()));
            }
            let c = super::sec_common::node_b64_decode(data.unwrap());
            bytes += c.len() as u64;
            if bytes > max_bytes {
                return Err(Fail::Msg(l("ui.c6dd88040dd0")));
            }
            handle.as_mut().unwrap().write_all(&c).map_err(|e| e.to_string())?;
        } else if ty == "end" {
            if current.as_deref() != Some(name.as_str()) {
                return Err(Fail::Msg("Invalid file end".into()));
            }
            handle = None;
            current = None;
            done += 1;
        } else {
            return Err(Fail::Msg("Invalid record".into()));
        }
        progress(json!({"operation": "import", "files": done, "bytes": bytes, "current": name}));
    }
    drop(handle);
    // the cipher's final(): tag check after the whole stream (Node: `await pumping`)
    let mut rest = Vec::new();
    let _ = gz.read_to_end(&mut rest);
    drop(gz);
    let _ = std::io::copy(&mut src, &mut std::io::sink());
    if let Some(g) = src.gcm.take() {
        use subtle::ConstantTimeEq as _;
        if !bool::from(g.tag().ct_eq(&tag)) {
            return Err(Fail::Msg("Unsupported state or unable to authenticate data".into()));
        }
    }
    if !complete {
        return Err(Fail::Msg("Archive is incomplete".into()));
    }
    if !plain {
        for name in super::credential_policy::FILES {
            if entries.iter().any(|e| e == name) || !o.root.join(name).exists() {
                continue;
            }
            let text = std::fs::read_to_string(o.root.join(name)).map_err(|e| e.to_string())?;
            let v: Value = serde_json::from_str(&text).map_err(|_| Fail::Corrupt)?;
            let mut value = super::credential_policy::sanitize(&v, "");
            if let Value::Object(m) = &mut value {
                if name == "settings.json" {
                    m.insert("liveOrdersEnabled".into(), json!(false));
                    m.insert("mockMode".into(), json!(true));
                }
                if name == "ai-settings.json" {
                    m.insert("aiTradingEnabled".into(), json!(false));
                }
                if name == "discord-settings.json" {
                    m.insert("enabled".into(), json!(false));
                }
            }
            std::fs::write(stage.join(name), stringify(&value)).map_err(|e| e.to_string())?;
            entries.push(name.to_string());
        }
    }
    if let Some(f) = o.before_commit.as_mut() {
        f();
    }
    let parent = o.root.parent().map(Path::to_path_buf).unwrap_or(o.root.clone());
    let backup = mkdtemp(&parent.join("openalgo-before-import-"))?;
    let hr = o.history_root.as_deref();
    let mut committed: Vec<String> = Vec::new();
    let mut replaced: Vec<(&Path, String)> = Vec::new();   // months and packs only a replaced index named
    let commit = (|| -> R<()> {
        for name in &entries {
            if name == "browser-settings.json" {
                continue;
            }
            let troot = archive_root(&o.root, hr, name);
            let target = join(troot, name);
            let mut p = target.clone();
            while p != troot && p.parent().is_some() {
                match std::fs::symlink_metadata(&p) {
                    Ok(m) if m.file_type().is_symlink() => return Err("Imported destination contains a symbolic link".into()),
                    _ => {}
                }
                p = p.parent().unwrap().to_path_buf();
            }
            let previous = join(&backup, name);
            if let Some(d) = previous.parent() {
                std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
            }
            if target.exists() {
                std::fs::copy(&target, &previous).map_err(|e| e.to_string())?;
            }
            if let Some(folder) = name.strip_suffix("index.json").filter(|f| f.contains("chart-history-v1/")) {
                if let (Ok(old), Ok(new)) = (std::fs::read(&target), std::fs::read(join(stage, name))) {
                    replaced.extend(penny_core::history_store::replaced_files(&old, &new).into_iter().map(|n| (troot, format!("{folder}{n}"))));
                }
            }
            if let Some(d) = target.parent() {
                std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
            }
            committed.push(name.clone());
            std::fs::copy(join(stage, name), &target).map_err(|e| e.to_string())?;
        }
        Ok(())
    })();
    if let Err(e) = commit {
        for name in committed.iter().rev() {
            let previous = join(&backup, name);
            let target = join(archive_root(&o.root, hr, name), name);
            if previous.exists() {
                let _ = std::fs::copy(&previous, &target);
            } else {
                let _ = std::fs::remove_file(&target);
            }
        }
        return Err(Fail::Msg(e));
    }
    // They go to the backup beside their index: left in place, every import over existing data kept a second copy of it.
    for (troot, name) in &replaced {
        let (from, to) = (join(troot, name), join(&backup, name));
        if let Some(d) = to.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        if std::fs::rename(&from, &to).is_err() && std::fs::copy(&from, &to).is_ok() {
            let _ = std::fs::remove_file(&from);
        }
    }
    Ok(json!({"files": done, "bytes": bytes, "browser": browser, "backup": backup.to_string_lossy()}))
}

// ---------------------------------------------------------------- channels

static BUSY: AtomicBool = AtomicBool::new(false);
type Hook = Arc<dyn Fn() -> BoxFut<()> + Send + Sync>;
static STOP_BACKGROUND: Mutex<Option<Hook>> = Mutex::new(None);

/// main.rs / background port: `app.openalgoStopBackground` (stops downloads and sockets before an import).
pub fn set_stop_background(f: Hook) {
    *STOP_BACKGROUND.lock().unwrap() = Some(f);
}
/// `{isBusy}` of the JS register() return value.
pub fn is_busy() -> bool {
    BUSY.load(Ordering::SeqCst)
}

async fn stop_background() {
    let f = STOP_BACKGROUND.lock().unwrap().clone();
    if let Some(f) = f {
        f().await;
    }
}

const BROWSER_JS: &str = "Object.fromEntries(Object.keys(localStorage).filter(k=>k.startsWith(\"desktop.\")||k.startsWith(\"openalgo\")||k.startsWith(\"oac-widget:\")||k.startsWith(\"penny.indicators.\")||k.startsWith(\"desk.\")||k.startsWith(\"flow.\")).map(k=>[k,localStorage.getItem(k)]))";

/// Test stand-in of the page's localStorage export (same object as the JS fake in contract-s10-sync.cjs).
fn test_browser() -> Value {
    json!({"desktop.theme": "dark", "openalgo.lang": "ko", "desk.secret": "x"})
}

async fn all_windows_js(ctx: &Ctx, code: &str) {
    let Some(app) = &ctx.app else { return };
    use tauri::Manager as _;
    let ids: Vec<u64> = app.webview_windows().keys().map(|l| crate::wins::win_id(l)).collect();
    for id in ids {
        let _ = sc::execute_js(ctx, id, code).await;
    }
}

fn active_history_root(ctx: &Ctx) -> PathBuf {
    let ud = ctx.user_data.to_string_lossy().into_owned();
    let cfg = super::history_location::read_config(&ud);
    let pick = |k: &str| cfg.as_ref().and_then(|c| c.get(k)).filter(|v| v.as_str().is_some_and(|s| !s.is_empty())).and_then(Value::as_str).map(PathBuf::from);
    pick("pendingMoveFrom").or_else(|| pick("root")).unwrap_or_else(|| ctx.user_data.clone())
}

fn extname(p: &str) -> String {
    let base = super::prefs_common::basename(p);
    match base.rfind('.') {
        Some(i) if i > 0 => base[i..].to_string(),
        _ => String::new(),
    }
}

async fn run(c: &crate::ipc::Call, operation: &str, charts: bool) -> R<Value> {
    let ctx = c.ctx.clone();
    let p = match c.args.first() {
        Some(v) if !crate::ipc::is_undef(v) && !v.is_null() && v != &json!(false) && v != &json!(0) && v != &json!("") => crate::ipc::unwrap(v.clone()),
        _ => json!({}),
    };
    let get = |k: &str| p.get(k).cloned();
    let exporting = operation.ends_with("export");
    let scope = if charts { "charts" } else { "all" };
    if super::security::locked() {
        return Err(l("ui.e42ef4bafaf6"));
    }
    if !charts {
        let pw = get("password");
        if !matches!(&pw, Some(Value::String(s)) if (8..=1024).contains(&len16(s))) {
            return Err(l("ui.19a7ae3e4875"));
        }
        if exporting {
            new_password(pw.as_ref())?;
        }
    }
    let ext = if charts { ".penny-data" } else { ".oaexport" };
    let source = get("source").filter(|s| match s {
        Value::String(x) => !x.is_empty(),
        Value::Null | Value::Bool(false) => false,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        _ => true,
    });
    let dropped = !exporting && source.is_some();
    let path: String = if dropped {
        let s = crate::jsutil::js_string(source.as_ref().unwrap());
        let abs = Path::new(&s).is_absolute() || s.starts_with('\\') || s.starts_with('/');
        let is_file = || std::fs::metadata(&s).map(|m| m.is_file());
        if !abs || extname(&s).to_lowercase() != ext {
            return Err(format!("{}{ext}{}", l("ui.9b9e99e05098"), l("ui.2e77067d668b")));
        }
        match is_file() {
            Ok(true) => {}
            Ok(false) => return Err(format!("{}{ext}{}", l("ui.9b9e99e05098"), l("ui.2e77067d668b"))),
            Err(e) => return Err(node_err(&e, "stat", Path::new(&s))),
        }
        s
    } else {
        let name = if charts { l("ui.62dec0a90431") } else { l("ui.af6083138ccb") };
        let exts = [&ext[1..]];
        let d = if exporting {
            let today = sc::iso(super::sec_common::now_ms())[..10].to_string();
            let file = format!("Penny-{}{today}{ext}", if charts { "chart-data-" } else { "" });
            Dialog {
                kind: Kind::Save,
                title: if charts { l("ui.6648c2c29927") } else { l("ui.401a8a1467ba") },
                default_path: Some(Path::new(&super::data_folders::export_folder(&ctx)).join(file).to_string_lossy().into_owned()),
                filter: Some((name, &exts[..])),
            }
        } else {
            Dialog { kind: Kind::OpenFile, title: if charts { l("ui.e70f454011e3") } else { l("ui.1a2a0c3318a2") }, default_path: None, filter: Some((name, &exts[..])) }
        };
        match show(&ctx, c.win, d).await {
            Some(x) => x,
            None => return Ok(json!({"cancelled": true})),
        }
    };
    let browser = if exporting && !charts {
        if ctx.app.is_none() {
            test_browser()
        } else {
            sc::execute_js(&ctx, c.win, BROWSER_JS).await?
        }
    } else {
        json!({})
    };
    if !exporting && !charts {
        stop_background().await;
        all_windows_js(&ctx, "window.desktopUI?.suspendPersistence()").await;
    }
    let root = ctx.user_data.clone();
    let history_root = Some(active_history_root(&ctx));
    let password = get("password");
    let include_data = charts || get("includeData") != Some(json!(false));
    let win = c.win;
    let ctx2 = ctx.clone();
    let rt = tokio::runtime::Handle::current();
    let path2 = path.clone();
    let mut data = tokio::task::spawn_blocking(move || {
        let mut last = 0.0f64;
        let mut progress = |mut state: Value| {
            let now = super::sec_common::now_ms();
            if now - last < 150.0 {
                return;
            }
            last = now;
            state["scope"] = json!(scope);
            ctx2.emit(win, "transfer:progress", vec![state]);
        };
        if exporting {
            export_archive(
                ExportOpts { root, history_root, destination: PathBuf::from(&path2), password, include_data, browser, scope, created_at: sc::iso(super::sec_common::now_ms()) },
                &mut progress,
            )
        } else {
            let mut before = || {
                if charts && rt.block_on(tokio::time::timeout(std::time::Duration::from_secs(30), stop_background())).is_err() {
                    crate::host::log("import: a download did not stop within 30 s");
                }
            };
            let r = import_archive(ImportOpts { root, history_root, source: PathBuf::from(&path2), password, scope, before_commit: Some(&mut before) }, &mut progress);
            if ctx2.app.is_some() {
                super::market_data::engine().stores.forget_all();
            }
            r
        }
    })
    .await
    .map_err(|e| e.to_string())??;
    if exporting {
        let dir = super::prefs_common::dirname(&path);
        super::data_folders::remember_export_folder(&ctx, &dir)?;
        data["saved"] = json!(path);
    }
    Ok(data)
}

pub fn register(r: &mut Router, _ctx: &Arc<Ctx>) {
    for (operation, charts) in [("export", false), ("import", false), ("charts-export", true), ("charts-import", true)] {
        r.handle(&format!("transfer:{operation}"), move |c| async move {
            if BUSY.swap(true, Ordering::SeqCst) {
                return Ok(json!({"ok": false, "error": {"message": l("ui.0bc50b5095b3")}}));
            }
            let res = run(&c, operation, charts).await;
            let out = match res {
                Ok(v) => json!({"ok": true, "data": crate::ipc::wrap(v)}),
                Err(m) => {
                    if !operation.ends_with("export") && !charts {
                        all_windows_js(&c.ctx, "window.desktopUI?.resumePersistence()").await;
                    }
                    json!({"ok": false, "error": {"message": m}})
                }
            };
            BUSY.store(false, Ordering::SeqCst);
            Ok(out)
        });
    }
    let _ = (num(0.0), Map::<String, Value>::new());
}

#[cfg(test)]
mod pack_tests {
    use super::*;
    use penny_core::history_store::{HistoryStore, MergeReq, ReadReq};
    /// Importing over a store that is in use: what the old index alone named goes to the backup, and the folder holds one copy.
    #[test]
    fn an_import_over_existing_data_leaves_no_old_packs() {
        let base = std::env::temp_dir().join(format!("penny-transfer-over-{}", random_uuid()));
        let (from, to) = (base.join("from"), base.join("to"));
        let req = |s: &str| MergeReq { symbol: s.into(), interval: "1d".into(), key_adjusted: true, adjust_check: false, skip_adjust_check: true };
        let days = |months: usize, close: f64| -> Vec<Value> { (0..months).map(|m| json!({"timestamp": format!("{}-{:02}-05T00:00:00.000-05:00", 2020 + m / 12, m % 12 + 1), "openPrice": "10", "highPrice": "99", "lowPrice": "9", "closePrice": format!("{}", close + m as f64 / 100.0), "volume": "5"})).collect() };
        let store = |root: &Path| {
            std::fs::create_dir_all(root).unwrap();
            let mut s = HistoryStore::new(&root.join("broker-history/yahoo-daily-v1/chart-history-v1").to_string_lossy());
            s.packs = true;
            s
        };
        let read = |s: &HistoryStore, sym: &str| s.read(&ReadReq { symbol: sym.into(), interval: "1d".into(), adjusted: true, before: f64::INFINITY, limit: 50000.0 }).unwrap().to_value()["candles"].clone();
        let (a, b) = (store(&from), store(&to));
        a.merge(&req("AAPL"), &days(24, 10.0)).unwrap();
        b.merge(&req("AAPL"), &days(12, 20.0)).unwrap();
        b.merge(&req("AAPL"), &days(1, 30.0)).unwrap();   // one month beside the pack
        b.merge(&req("MSFT"), &days(12, 40.0)).unwrap();   // not in the archive: untouched
        let (old, msft) = (read(&b, "AAPL"), read(&b, "MSFT"));
        let archive = base.join("x.penny-data");
        export_archive(ExportOpts { root: from.clone(), history_root: None, destination: archive.clone(), password: None, include_data: true, browser: json!({}), scope: "charts", created_at: "2026-12-29T00:00:00.000Z".into() }, &mut |_| {}).unwrap();
        let import = || {
            let mut stopped = 0;
            let done = import_archive(ImportOpts { root: to.clone(), history_root: None, source: archive.clone(), password: None, scope: "charts", before_commit: Some(&mut || stopped += 1) }, &mut |_| {}).unwrap();
            assert_eq!(stopped, 1, "downloads are stopped before the first file is replaced");
            PathBuf::from(done["backup"].as_str().unwrap())
        };
        let dir = to.join("broker-history/yahoo-daily-v1/chart-history-v1/AAPL--1d--adjusted");
        let check = || {
            let idx: Value = serde_json::from_slice(&std::fs::read(dir.join("index.json")).unwrap()).unwrap();
            let named: std::collections::HashSet<String> = idx["months"].as_object().unwrap().values().map(|m| match m["pack"].as_str() { Some(p) => format!("pack-{p}.bin"), None => m["file"].as_str().unwrap().to_string() }).collect();
            let there: std::collections::HashSet<String> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n != "index.json").collect();
            assert_eq!(there, named, "every file of the folder is one the index names");
        };
        let backup = import();
        check();
        assert_eq!(read(&store(&backup), "AAPL"), old, "the backup alone is a whole store");
        // the running app: with what it read before the import it would write the old index back
        b.forget_all();
        assert_eq!(read(&b, "AAPL"), read(&a, "AAPL"));
        b.merge(&req("AAPL"), &days(1, 50.0)).unwrap();
        assert_eq!(read(&b, "AAPL").as_array().unwrap().len(), 24);
        import();
        check();
        b.forget_all();
        assert!(read(&b, "AAPL") == read(&a, "AAPL") && read(&b, "MSFT") == msft);
        std::fs::remove_dir_all(&base).unwrap();
    }
    #[test]
    fn a_packed_store_is_exported_as_month_files() {
        let base = std::env::temp_dir().join(format!("penny-transfer-pack-{}", random_uuid()));
        let (from, to) = (base.join("from"), base.join("to"));
        std::fs::create_dir_all(&from).unwrap();
        std::fs::create_dir_all(&to).unwrap();
        let read = |root: &Path| {
            let r = ReadReq { symbol: "AAPL".into(), interval: "1d".into(), adjusted: true, before: f64::INFINITY, limit: 50000.0 };
            HistoryStore::new(&root.join("chart-history-v1").to_string_lossy()).read(&r).unwrap().to_value()["candles"].clone()
        };
        let days: Vec<Value> = (0..24).map(|m| json!({"timestamp": format!("{}-{:02}-05T00:00:00.000-05:00", 2020 + m / 12, m % 12 + 1), "openPrice": "10", "highPrice": "12", "lowPrice": "9", "closePrice": format!("{}", 10.0 + m as f64 / 100.0), "volume": "5"})).collect();
        let mut s = HistoryStore::new(&from.join("chart-history-v1").to_string_lossy());
        s.packs = true;
        s.merge(&MergeReq { symbol: "AAPL".into(), interval: "1d".into(), key_adjusted: true, adjust_check: false, skip_adjust_check: true }, &days).unwrap();
        let archive = base.join("x.penny-data");
        let out = export_archive(ExportOpts { root: from.clone(), history_root: None, destination: archive.clone(), password: None, include_data: true, browser: json!({}), scope: "charts", created_at: "2026-12-29T00:00:00.000Z".into() }, &mut |_| {}).unwrap();
        assert_eq!(out["files"], 25);
        import_archive(ImportOpts { root: to.clone(), history_root: None, source: archive, password: None, scope: "charts", before_commit: None }, &mut |_| {}).unwrap();
        let names: Vec<String> = std::fs::read_dir(to.join("chart-history-v1").join("AAPL--1d--adjusted")).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        assert!(names.len() == 25 && names.iter().all(|n| n == "index.json" || n.ends_with(".json.gz")), "{names:?}");
        assert_eq!(read(&to), read(&from));
        assert_eq!(read(&to).as_array().unwrap().len(), 24);
        std::fs::remove_dir_all(&base).unwrap();
    }
}
