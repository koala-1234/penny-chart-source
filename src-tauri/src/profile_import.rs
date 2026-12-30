//! First-run import of an Electron Penny Chart profile (Beta `%APPDATA%\penny-chart-private-test` or the official
//! `%APPDATA%\penny-chart`) into the Rust edition's userData. Same rules as `tools/import-electron-profile.cjs`, without
//! Node. Runs from main.rs before anything reads or writes userData (before the Tauri builder / `boot::setup`).
//!
//! - Runs only when the Rust userData holds no app data yet ([`rust_profile_empty`]) and no [`MARKER`] is there.
//!   With `PENNY_USER_DATA` set (tests, dev runs) it runs only when `PENNY_IMPORT_FROM=<electron userData>` asks for it.
//! - The Electron folder is only read. Chromium's own folders, lock / instance markers, `chart-history-v1`,
//!   (`broker-history` IS copied, by the user's choice: ~570k files on a real profile, ~8 min of a windowless first start),
//!   `history-location.json` / `.choice` are not copied; everything else is (recursively, no symlinks).
//! - Every Electron 'v10' secret (AES-256-GCM, key = `Local State` os_crypt.encrypted_key, "DPAPI" + DPAPI blob) in the
//!   copied top-level JSON files (string values, `enc:` prefix kept), whole-file `enc:` texts and binary `*.dpapi` files is
//!   re-encrypted as the raw DPAPI blob `safe_storage::raw_decrypt` reads. JSON files are edited in place (only the
//!   secret strings change; formatting is kept). Secrets never reach the log.
//! - The bar store: one in its default place (inside an Electron profile) is COPIED into the new profile's own default place,
//!   so removing the old version cannot take it away; it needs its size + 5 GB free, else (or when a bar file cannot be
//!   read) the Rust `history-location.json` keeps pointing at the old one (logged). A store in a folder the user chose stays
//!   where it is and is shared.
//! - `*.tmp` files are left out. A file that is locked or just being replaced is retried; then the files that matter
//!   ([`is_core`]: the profile's own top-level files and [`CORE_DIRS`]) fail the import, others are skipped and counted
//!   (marker `skipped`, log).
//! - The pages' localStorage (scripts, workspaces, tags, saved screens, AI chats, recipes) is read out of Chromium's LevelDB into
//!   [`PAGE_STORAGE`]; the first page of the app puts every key it does not have yet into its own localStorage and merges
//!   the user's own lists (shim.js). A profile imported before 4.0.3 gets them at its next start ([`late_page_storage`]).
//!   Pictures (IndexedDB) and cookies do not come over.
//! - Built in a sibling folder `<userData>.import-<pid>`, then renamed into place (retried for 60 s: antivirus / indexer). A
//!   finished folder is kept when that fails and used again by the next try if the Electron profile did not change since. Into
//!   an existing app-data-free folder it goes entry by entry with a journal ([`JOURNAL`]); an interrupted move is finished at
//!   the next start, or undone when the user chooses to start empty.
//! - A failure never starts an empty app by itself: the user picks retry / start empty / quit (import_ui.rs). Only "start
//!   empty" writes the [`MARKER`] (status "empty"); an old "failed" marker does not block a new try. While the Electron app is
//!   running ([`electron_running`]) the user is asked to close it; it is never closed from here. A progress window is shown.
//! - Second start during an import: waits for the lock up to 30 min, then says so and quits (never imports without the lock).
//! - With `PENNY_IMPORT_FROM` (tests, `--ipc-harness`) no window opens: a failure ends the process with exit code 3 and
//!   leaves no marker, or starts empty with `PENNY_IMPORT_CHOICE=empty`. `PENNY_IMPORT_FREE_BYTES` then fakes the free space.
//!   `PENNY_IMPORT_UI=1` brings the windows back (manual check on a test profile).
//! - The Electron app had no such import: all of this is new in the Rust edition.
use crate::host::log;
use crate::import_ui as ui;
use std::sync::atomic::Ordering::SeqCst;
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};

/// Written into the Rust userData after an import (status "ok") or when the user chose to start empty ("empty"): never run
/// twice. In a temp folder it means "complete".
pub const MARKER: &str = "electron-import.json";
/// In the Rust userData while a finished import is moved in entry by entry: `{tmp, entries}`.
const JOURNAL: &str = "electron-import.partial.json";
/// `{key: value}` of the Electron pages' localStorage, until a page took it (then `.done`).
pub const PAGE_STORAGE: &str = "electron-page-storage.json";
/// Top-level folders with the user's own content (the rest are caches that can be downloaded again).
const CORE_DIRS: &[&str] = &["ai-workspace", "extensions", "modules", "options", "trading-agents"];
const STORE: &str = penny_core::history_location::SUB;
/// Free space that must stay after the bar store was copied.
const SPARE: u64 = 5 << 30;
const RENAME_WAIT: std::time::Duration = std::time::Duration::from_secs(60);
const CANCELLED: &str = "cancelled";

/// Chromium / Electron runtime entries of an Electron userData (top level) that are never copied.
const SKIP: &[&str] = &[
    "Cache", "Code Cache", "Crashpad", "DIPS", "DIPS-wal", "DawnCache", "DawnGraphiteCache", "DawnWebGPUCache", "DevToolsActivePort",
    "Dictionaries", "GPUCache", "GPUPersistentCache", "GrShaderCache", "IndexedDB", "Local State", "Local Storage", "Network",
    "Partitions", "Preferences", "Service Worker", "Session Storage", "ShaderCache", "Shared Dictionary", "SharedStorage",
    "Trust Tokens", "Trust Tokens-journal", "WebStorage", "blob_storage", "databases", "VideoDecodeStats", "Origin Trials",
    "Cookies", "Cookies-journal", "Network Persistent State", "TransportSecurity", "QuotaManager", "QuotaManager-journal",
    "first_party_sets.db", "first_party_sets.db-journal", "declarative_performance_observer.db",
    "declarative_performance_observer.db-journal", "SingletonLock", "SingletonCookie", "SingletonSocket", "lockfile",
    "instance.json", "history-location.json", "history-location.choice", "chart-history-v1", "WebView2", "EBWebView", MARKER, JOURNAL,
];
/// Top-level entries of the Rust userData that do not count as app data (webview / runtime / installer leftovers).
const IGNORE_RUST: &[&str] = &["WebView2", "EBWebView", "Partitions", "Crashpad", "instance.json", "lockfile", "history-location.choice", MARKER];
/// Files that mean "this Electron profile has app data" (history_location::has_existing_data + the layout file).
const APP_FILES: &[&str] = &["settings.json", "app-preferences.json", "desktop-layout.json", "layout.json"];

fn skip_name(n: &str) -> bool {
    SKIP.iter().any(|s| s.eq_ignore_ascii_case(n))
}

/// The Rust userData has no app data: missing, or only webview / runtime entries, logs and our own marker.
pub fn rust_profile_empty(dir: &Path) -> bool {
    let Ok(rd) = std::fs::read_dir(dir) else { return !dir.exists() };
    for e in rd.flatten() {
        let n = e.file_name().to_string_lossy().into_owned();
        if IGNORE_RUST.iter().any(|s| s.eq_ignore_ascii_case(&n)) || n.to_ascii_lowercase().ends_with(".log") {
            continue;
        }
        return false;
    }
    true
}

fn has_app_data(dir: &Path) -> bool {
    APP_FILES.iter().any(|f| dir.join(f).is_file())
}

/// Newest mtime of the profile's own top-level files (Chromium entries and logs left out).
fn app_mtime(dir: &Path) -> Option<std::time::SystemTime> {
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            !skip_name(&n) && !n.to_ascii_lowercase().ends_with(".log") && e.file_type().map(|t| t.is_file()).unwrap_or(false)
        })
        .filter_map(|e| e.metadata().ok()?.modified().ok())
        .max()
}

/// Source profile: `PENNY_IMPORT_FROM`, else the Beta / official folder with app data, the most recently used one.
fn pick_source() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("PENNY_IMPORT_FROM").filter(|s| !s.is_empty()) {
        let p = PathBuf::from(p);
        return has_app_data(&p).then_some(p);
    }
    let appdata = PathBuf::from(std::env::var_os("APPDATA")?);
    ["penny-chart-private-test", "penny-chart"]
        .iter()
        .map(|n| appdata.join(n))
        .filter(|p| has_app_data(p))
        .max_by_key(|p| app_mtime(p).unwrap_or(std::time::UNIX_EPOCH))
}

/// The profile needs no import any more. (Status "failed" was written by 4.0.0 test builds: try again.)
fn marker_done(target: &Path) -> bool {
    match std::fs::read_to_string(target.join(MARKER)) {
        Ok(t) => serde_json::from_str::<Value>(&t).ok().and_then(|v| v.get("status").and_then(|s| s.as_str()).map(|s| s != "failed")).unwrap_or(true),
        Err(e) => e.kind() != std::io::ErrorKind::NotFound,
    }
}
fn needed(target: &Path) -> bool {
    target.join(JOURNAL).exists() || (!marker_done(target) && rust_profile_empty(target))
}

/// main.rs entry: import when this is the first run of the Rust edition on a PC that has an Electron profile. May end the
/// process (the user chose to quit, lock timeout, `PENNY_IMPORT_FROM` with a failed import).
pub fn run_if_needed() {
    let explicit = std::env::var_os("PENNY_IMPORT_FROM").filter(|s| !s.is_empty()).is_some();
    if std::env::var_os("PENNY_USER_DATA").filter(|s| !s.is_empty()).is_some() && !explicit {
        return;
    }
    let quiet = explicit && std::env::var("PENNY_IMPORT_UI").as_deref() != Ok("1");
    let target = crate::ipc::user_data_dir();
    if !needed(&target) {
        late_page_storage(&target);
        return;
    }
    if pick_source().is_none() && !target.join(JOURNAL).exists() {
        return;
    }
    // runs before the single-instance lock: a second start waits here until the first one finished its import
    let lock = match ImportLock::acquire(&target) {
        Ok(l) => l,
        Err(e) => {
            log(&format!("profile import: no lock ({e}), quitting"));
            if !quiet {
                let body = ui::tr(
                    "다른 Penny Chart가 아직 이전 자료를 가져오고 있거나, 자료 폴더에 쓸 수 없습니다. 잠시 뒤 다시 실행해 주세요.",
                    "Another Penny Chart is still importing the previous data, or the data folder cannot be written. Please start again in a moment.",
                );
                ui::ask(&ui::tr("지금은 시작할 수 없습니다", "Cannot start now"), &format!("{body}\n\n{e}"), &[ui::tr("닫기", "Close")], 0);
            }
            std::process::exit(if quiet { 3 } else { 0 });
        }
    };
    while needed(&target) {
        let from = pick_source();
        if from.is_none() && !target.join(JOURNAL).exists() {
            break;
        }
        if let Some(f) = from.as_deref().filter(|f| electron_running(f)) {
            log(&format!("profile import: the Electron app is running with {}", f.display()));
            if !quiet {
                let quit = ui::ask(
                    &ui::tr("이전 버전의 Penny Chart가 켜져 있습니다", "The previous Penny Chart is running"),
                    &ui::tr(
                        "설정과 자료를 안전하게 가져오려면 이전 버전을 먼저 완전히 종료해 주세요.\n작업 표시줄 오른쪽 알림 영역(트레이)의 Penny Chart 아이콘을 오른쪽 클릭해 종료한 뒤 [다시 시도]를 누르세요.",
                        "To import your settings and data safely, close the previous version first.\nRight-click its icon in the notification area (tray), quit it, then press 'Try again'.",
                    ),
                    &[ui::tr("다시 시도", "Try again"), ui::tr("종료", "Quit")],
                    1,
                );
                if quit == 1 {
                    drop(lock);
                    std::process::exit(0);
                }
                continue;
            }
        }
        let t0 = std::time::Instant::now();
        let window = (!quiet).then(ui::progress);
        let r = attempt(from.as_deref(), &target);
        let cancelled = ui::CANCEL.load(SeqCst);
        drop(window);
        let e = match r {
            Ok(s) => {
                log(&format!("profile import: done in {} ms ({s})", t0.elapsed().as_millis()));
                break;
            }
            Err(e) => e,
        };
        log(&format!("profile import: failed after {} ms: {e}", t0.elapsed().as_millis()));
        if cancelled {
            drop(lock);
            std::process::exit(0);
        }
        let choice = if quiet {
            if std::env::var("PENNY_IMPORT_CHOICE").as_deref() == Ok("empty") { 1 } else { 2 }
        } else {
            ui::ask(
                &ui::tr("이전 자료를 가져오지 못했습니다", "Your previous data could not be imported"),
                &format!(
                    "{}\n\n{e}",
                    ui::tr(
                        "이전 버전의 설정과 자료는 그대로 있습니다. 백신이나 다른 프로그램이 파일을 쓰고 있거나 디스크 공간이 부족할 수 있습니다.\n[빈 상태로 시작]을 고르면 다음부터는 가져오기를 묻지 않습니다.",
                        "The previous version's settings and data are untouched. Antivirus or another program may be using a file, or the disk may be full.\nIf you choose 'Start empty', the import is not offered again.",
                    )
                ),
                &[ui::tr("다시 시도", "Try again"), ui::tr("빈 상태로 시작", "Start empty"), ui::tr("종료", "Quit")],
                2,
            )
        };
        match choice {
            0 => continue,
            1 => {
                if let Err(e) = start_empty(from.as_deref(), &target, &e) {
                    log(&format!("profile import: start empty: {e}"));
                }
                break;
            }
            _ => {
                drop(lock);
                std::process::exit(if quiet { 3 } else { 0 })
            }
        }
    }
    drop(lock);
}

/// A profile that 4.0.0 - 4.0.2 imported (or that was copied by hand: no marker) has everything but the pages' localStorage,
/// which came with 4.0.3: take that now, once. Not when the user chose to start empty. Never stops the start.
fn late_page_storage(target: &Path) {
    let read = || match std::fs::read_to_string(target.join(MARKER)) {
        Ok(t) => serde_json::from_str::<Value>(&t).ok(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(json!({})),
        Err(_) => None,
    };
    let wanted = |m: &Value| m.get("pageStorage").is_none() && matches!(m.get("status").and_then(|s| s.as_str()), None | Some("ok"));
    let Some(m) = read().filter(|m| wanted(m)) else { return };
    let has_pages = |p: &PathBuf| p.join("Local Storage").join("leveldb").join("CURRENT").is_file();
    let explicit = std::env::var_os("PENNY_IMPORT_FROM").filter(|s| !s.is_empty()).map(PathBuf::from);
    let Some(from) = explicit.or_else(|| m.get("source").and_then(|s| s.as_str()).map(PathBuf::from).filter(has_pages)).or_else(pick_source).filter(has_pages) else { return };
    // a page of the running app would keep its own copy in memory and write it back over the merged one
    let pid = std::fs::read_to_string(target.join("instance.json")).ok().and_then(|s| serde_json::from_str::<Value>(&s).ok()).and_then(|v| v.get("pid")?.as_u64());
    #[cfg(windows)]
    if pid.is_some_and(|p| p != std::process::id() as u64 && crate::win32::process_name(p as u32).unwrap_or_default().eq_ignore_ascii_case("penny-chart-rust.exe")) {
        return;
    }
    if electron_running(&from) {
        log("profile import: page storage later, the Electron app is running");
        return;
    }
    let Ok(_lock) = ImportLock::acquire(target) else { return };
    let Some(mut m) = read().filter(|m| wanted(m)) else { return };
    log(&format!("profile import: page storage only, from {}", from.display()));
    let n = import_page_storage(&from, target);
    if m.get("status").is_none() {
        m["status"] = json!("ok");
        m["source"] = json!(from.to_string_lossy());
        m["time"] = json!(crate::mods::ai_common::now_iso());
    }
    m["pageStorage"] = n;
    if let Err(e) = std::fs::write(target.join(MARKER), serde_json::to_string_pretty(&m).unwrap_or_default()) {
        log(&format!("profile import: {MARKER}: {e}"));
    }
}

/// The user's choice: undo what an interrupted move left, drop the temp folders, write the marker.
fn start_empty(from: Option<&Path>, target: &Path, error: &str) -> Result<(), String> {
    if let Some((tmp, entries)) = read_journal(target) {
        for n in entries {
            if !tmp.join(&n).exists() && target.join(&n).exists() {
                rename_wait(&target.join(&n), &tmp.join(&n))?;
            }
        }
    }
    let _ = std::fs::remove_file(target.join(JOURNAL));
    for t in temps(target) {
        let _ = std::fs::remove_dir_all(t);
    }
    std::fs::create_dir_all(target).map_err(|e| e.to_string())?;
    let m = json!({"source": from.map(|f| f.to_string_lossy()), "time": crate::mods::ai_common::now_iso(), "status": "empty", "error": error});
    std::fs::write(target.join(MARKER), serde_json::to_string_pretty(&m).unwrap_or_default()).map_err(|e| e.to_string())
}

/// The Electron app runs with this profile: Chromium keeps `lockfile` open (sharing reads only) while it runs; else the pid
/// in `instance.json` belongs to a Penny Chart / OpenAlgo / Electron program.
fn electron_running(from: &Path) -> bool {
    #[cfg(windows)]
    {
        let mut o = std::fs::OpenOptions::new();
        o.write(true);
        std::os::windows::fs::OpenOptionsExt::share_mode(&mut o, 7);
        if let Err(e) = o.open(from.join("lockfile")) {
            if e.raw_os_error() == Some(32) {
                return true;
            }
        }
        let pid = std::fs::read_to_string(from.join("instance.json")).ok().and_then(|s| serde_json::from_str::<Value>(&s).ok()).and_then(|v| v.get("pid")?.as_u64());
        let name = pid.and_then(|p| crate::win32::process_name(p as u32)).unwrap_or_default().to_lowercase();
        return name != "penny-chart-rust.exe" && ["penny chart", "openalgo", "electron.exe", "tossdesk"].iter().any(|n| name.contains(n));
    }
    #[cfg(not(windows))]
    {
        let _ = from;
        false
    }
}

/// `<userData>.import.lock` beside the profile, opened without sharing: released by Windows when the process ends, so a
/// crashed import never blocks the next start. Err after 30 minutes, or at once when the file cannot be created at all.
struct ImportLock(Option<(std::fs::File, PathBuf)>);
impl ImportLock {
    fn acquire(target: &Path) -> Result<ImportLock, String> {
        let parent = target.parent().ok_or("userData has no parent folder")?;
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        let p = parent.join(format!("{}.import.lock", name_of(target)));
        let t0 = std::time::Instant::now();
        let mut logged = false;
        loop {
            let mut o = std::fs::OpenOptions::new();
            o.write(true).create(true).truncate(false);
            #[cfg(windows)]
            std::os::windows::fs::OpenOptionsExt::share_mode(&mut o, 0);
            let e = match o.open(&p) {
                Ok(f) => return Ok(ImportLock(Some((f, p)))),
                Err(e) => e,
            };
            // 32 = held; 5 = being deleted by the process that just finished, else no right to write here
            let max = match e.raw_os_error() {
                Some(32) => lock_wait(),
                Some(5) => 10,
                _ => 0,
            };
            if t0.elapsed() >= std::time::Duration::from_secs(max) {
                return Err(format!("{}: {e}", p.display()));
            }
            if !logged {
                log("profile import: another start is importing, waiting");
                logged = true;
            }
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
    }
}
/// 30 minutes; `PENNY_IMPORT_LOCK_SECS` only together with `PENNY_IMPORT_FROM` (contract test).
fn lock_wait() -> u64 {
    test_number("PENNY_IMPORT_LOCK_SECS").unwrap_or(1800)
}
fn test_number(k: &str) -> Option<u64> {
    std::env::var_os("PENNY_IMPORT_FROM").filter(|s| !s.is_empty())?;
    std::env::var(k).ok()?.parse().ok()
}
impl Drop for ImportLock {
    fn drop(&mut self) {
        if let Some((f, p)) = self.0.take() {
            drop(f);
            let _ = std::fs::remove_file(p);
        }
    }
}

#[derive(Default)]
struct Stats {
    files: u64,
    dirs: u64,
    bytes: u64,
    skipped_links: u64,
    converted: u64,
    failed: u64,
    skipped: u64,
    skipped_names: Vec<String>,
}

/// The Electron os_crypt key, read on the first 'v10' value (a profile without secrets needs no `Local State`).
struct Keys {
    from: PathBuf,
    key: Option<Result<Vec<u8>, String>>,
}
impl Keys {
    fn get(&mut self) -> Result<&[u8], String> {
        if self.key.is_none() {
            self.key = Some(electron_key(&self.from));
        }
        match self.key.as_ref().unwrap() {
            Ok(k) => Ok(k),
            Err(e) => Err(e.clone()),
        }
    }
}
impl Drop for Keys {
    fn drop(&mut self) {
        if let Some(Ok(k)) = self.key.as_mut() {
            k.iter_mut().for_each(|b| *b = 0);
        }
    }
}

fn lenient_b64(s: &str) -> Option<Vec<u8>> {
    use base64::engine::{general_purpose::GeneralPurpose, general_purpose::GeneralPurposeConfig, DecodePaddingMode};
    use base64::Engine as _;
    const E: GeneralPurpose = GeneralPurpose::new(
        &base64::alphabet::STANDARD,
        GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent).with_decode_allow_trailing_bits(true),
    );
    E.decode(s.trim_end_matches('=')).ok()
}
fn b64(b: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(b)
}

fn electron_key(from: &Path) -> Result<Vec<u8>, String> {
    let text = std::fs::read_to_string(from.join("Local State")).map_err(|e| format!("Local State: {e}"))?;
    let ls: Value = serde_json::from_str(&text).map_err(|_| "Local State is not valid JSON".to_string())?;
    let enc = ls.get("os_crypt").and_then(|o| o.get("encrypted_key")).and_then(|v| v.as_str()).ok_or("Local State has no os_crypt key")?;
    let w = lenient_b64(enc).ok_or("unexpected os_crypt key format")?;
    if w.len() < 6 || &w[..5] != b"DPAPI" {
        return Err("unexpected os_crypt key format".into());
    }
    #[cfg(windows)]
    let k = crate::win32::unprotect(&w[5..]).map_err(|e| format!("os_crypt key: {e}"))?;
    #[cfg(not(windows))]
    let k: Vec<u8> = return Err("DPAPI needs Windows".into());
    if k.len() != 32 {
        return Err("unexpected os_crypt key length".into());
    }
    Ok(k)
}

fn is_v10(b: &[u8]) -> bool {
    b.len() >= 3 + 12 + 16 && &b[..3] == b"v10"
}

/// v10 blob -> raw DPAPI blob. Err(true) = no key (fatal), Err(false) = this value did not decrypt (counted, kept).
fn rewrap(keys: &mut Keys, b: &[u8]) -> Result<Vec<u8>, bool> {
    use aes_gcm::aead::{Aead as _, KeyInit as _};
    let key = keys.get().map_err(|_| true)?;
    let cipher = aes_gcm::Aes256Gcm::new_from_slice(key).map_err(|_| true)?;
    let mut clear = cipher.decrypt(aes_gcm::Nonce::from_slice(&b[3..15]), &b[15..]).map_err(|_| false)?;
    #[cfg(windows)]
    let out = crate::win32::protect(&clear).map_err(|_| false);
    #[cfg(not(windows))]
    let out: Result<Vec<u8>, bool> = Err(false);
    clear.iter_mut().for_each(|x| *x = 0);
    out
}

fn is_b64_text(s: &str) -> bool {
    // tools/import-electron-profile.cjs: /^(?:enc:)?[A-Za-z0-9+/]{20,}={0,2}$/
    let s = s.strip_prefix("enc:").unwrap_or(s);
    let body = s.trim_end_matches('=');
    s.len() - body.len() <= 2 && body.len() >= 20 && body.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'+' || c == b'/')
}

/// One JSON string value: Some(new text) when it held a 'v10' secret that converted.
fn convert_value(keys: &mut Keys, v: &str, st: &mut (u64, u64)) -> Result<Option<String>, String> {
    if !is_b64_text(v) {
        return Ok(None);
    }
    let pre = if v.starts_with("enc:") { "enc:" } else { "" };
    let Some(b) = lenient_b64(&v[pre.len()..]) else { return Ok(None) };
    if !is_v10(&b) {
        return Ok(None);
    }
    match rewrap(keys, &b) {
        Ok(o) => {
            st.0 += 1;
            Ok(Some(format!("{pre}{}", b64(&o))))
        }
        Err(true) => Err(keys.get().err().unwrap_or_default()),
        Err(false) => {
            st.1 += 1;
            Ok(None)
        }
    }
}

/// Whole-file `enc:` text or a JSON document: the text with every 'v10' secret re-encrypted (None = unchanged).
/// Only string values change (object keys stay); the rest of the text is kept byte for byte.
fn convert_text(keys: &mut Keys, text: &str, st: &mut (u64, u64)) -> Result<Option<String>, String> {
    // whole-file `enc:<base64 v10>` (relay.json): /^enc:[A-Za-z0-9+/=]+\s*$/
    if let Some(rest) = text.strip_prefix("enc:") {
        let body = rest.trim_end();
        if !body.is_empty() && body.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'+' || c == b'/' || c == b'=') {
            let Some(b) = lenient_b64(body) else { return Ok(None) };
            if !is_v10(&b) {
                return Ok(None);
            }
            return match rewrap(keys, &b) {
                Ok(o) => {
                    st.0 += 1;
                    Ok(Some(format!("enc:{}", b64(&o))))
                }
                Err(true) => Err(keys.get().err().unwrap_or_default()),
                Err(false) => {
                    st.1 += 1;
                    Ok(None)
                }
            };
        }
    }
    if serde_json::from_str::<serde::de::IgnoredAny>(text).is_err() {
        return Ok(None);
    }
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let (mut last, mut i, mut changed) = (0usize, 0usize, false);
    while i < bytes.len() {
        if bytes[i] != b'"' {
            i += 1;
            continue;
        }
        let start = i;
        i += 1;
        let mut esc = false;
        while i < bytes.len() {
            match bytes[i] {
                b'\\' => {
                    esc = true;
                    i += 2;
                    continue;
                }
                b'"' => break,
                _ => i += 1,
            }
        }
        let end = i.min(bytes.len()); // closing quote
        i = end + 1;
        // a key is followed by ':'
        let mut j = i;
        while j < bytes.len() && (bytes[j] as char).is_ascii_whitespace() {
            j += 1;
        }
        if j < bytes.len() && bytes[j] == b':' {
            continue;
        }
        let raw = &text[start + 1..end];
        let value = if esc { serde_json::from_str::<String>(&text[start..=end]).unwrap_or_default() } else { raw.to_string() };
        if let Some(n) = convert_value(keys, &value, st)? {
            out.push_str(&text[last..start + 1]);
            out.push_str(&n);
            last = end;
            changed = true;
        }
    }
    if !changed {
        return Ok(None);
    }
    out.push_str(&text[last..]);
    Ok(Some(out))
}

/// What a file that cannot be copied means.
#[derive(Clone, Copy, PartialEq)]
enum Policy {
    /// the user's own data, bar store: the copy fails
    Core,
    /// a cache: left out and counted
    Cache,
}
fn is_core(top: &str, dir: bool) -> bool {
    if dir {
        return CORE_DIRS.iter().any(|d| d.eq_ignore_ascii_case(top));
    }
    !top.to_ascii_lowercase().ends_with(".log")
}
fn is_tmp(n: &std::ffi::OsStr) -> bool {
    n.to_string_lossy().to_ascii_lowercase().ends_with(".tmp")
}
fn disk_full(e: &std::io::Error) -> bool {
    matches!(e.raw_os_error(), Some(39 | 112)) // ERROR_HANDLE_DISK_FULL / ERROR_DISK_FULL
}
/// Locked by another program, or being replaced right now.
fn transient(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::NotFound || matches!(e.raw_os_error(), Some(5 | 32 | 33 | 303))
}
/// One file: Ok(Some(bytes)), Ok(None) = it is gone (deleted or renamed since the folder was listed). Locked files are tried
/// again for `wait`; a file that changed while it was read is read again.
fn copy_file(src: &Path, dst: &Path, wait: std::time::Duration) -> std::io::Result<Option<u64>> {
    let t0 = std::time::Instant::now();
    loop {
        let stamp = || std::fs::symlink_metadata(src).ok().map(|m| (m.len(), m.modified().ok()));
        let before = stamp();
        match std::fs::copy(src, dst) {
            Ok(n) if before == stamp() || t0.elapsed() >= wait => return Ok(Some(n)),
            Ok(_) => {}
            Err(e) if disk_full(&e) || !transient(&e) => return Err(e),
            Err(e) => {
                // a replaced file is missing only for a moment
                if e.kind() == std::io::ErrorKind::NotFound && t0.elapsed() >= wait.min(std::time::Duration::from_millis(300)) {
                    return if src.exists() { Err(e) } else { Ok(None) };
                }
                if t0.elapsed() >= wait || ui::CANCEL.load(SeqCst) {
                    return Err(e);
                }
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// Copies the folders `dirs` (src, dst, policy) with 16 threads: folders are listed by any worker and their files are handed
/// out in batches, so one folder with 200k files is copied in parallel too (profiles hold up to ~1M small files:
/// broker-history, market-data). Symlinks / junctions and `*.tmp` are left out. The first fatal error stops every worker.
fn copy_dirs(dirs: Vec<(PathBuf, PathBuf, Policy)>, s: &mut Stats) -> Result<(), String> {
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize};
    use std::sync::{Condvar, Mutex};
    enum Job {
        Dir(PathBuf, PathBuf, Policy),
        Files(Vec<(PathBuf, PathBuf)>, Policy),
    }
    struct Shared {
        queue: Mutex<Vec<Job>>,
        cv: Condvar,
        busy: AtomicUsize,
        stop: AtomicBool,
        err: Mutex<Option<String>>,
        files: AtomicU64,
        dirs: AtomicU64,
        bytes: AtomicU64,
        links: AtomicU64,
        skipped: AtomicU64,
        names: Mutex<Vec<String>>,
    }
    let sh = Shared {
        queue: Mutex::new(dirs.into_iter().map(|(a, b, p)| Job::Dir(a, b, p)).collect()),
        cv: Condvar::new(),
        busy: AtomicUsize::new(0),
        stop: AtomicBool::new(false),
        err: Mutex::new(None),
        files: AtomicU64::new(0),
        dirs: AtomicU64::new(0),
        bytes: AtomicU64::new(0),
        links: AtomicU64::new(0),
        skipped: AtomicU64::new(0),
        names: Mutex::new(Vec::new()),
    };
    // a file / folder that stayed unreadable: fatal for Core and on a full disk, else counted
    let refuse = |sh: &Shared, p: &Path, e: std::io::Error, pol: Policy| -> Result<(), String> {
        if pol == Policy::Core || disk_full(&e) {
            return Err(format!("{}: {e}", p.display()));
        }
        sh.skipped.fetch_add(1, SeqCst);
        let mut g = sh.names.lock().unwrap();
        if g.len() < 20 {
            g.push(format!("{}: {e}", p.display()));
        }
        Ok(())
    };
    let push = |sh: &Shared, jobs: Vec<Job>| {
        if !jobs.is_empty() {
            sh.queue.lock().unwrap().extend(jobs);
            sh.cv.notify_all();
        }
    };
    let run = |sh: &Shared, job: Job| -> Result<(), String> {
        let stopped = || -> Result<bool, String> {
            if ui::CANCEL.load(SeqCst) {
                return Err(CANCELLED.into());
            }
            Ok(sh.stop.load(SeqCst))
        };
        match job {
            Job::Files(list, pol) => {
                for (src, dst) in list {
                    if stopped()? {
                        return Ok(());
                    }
                    // many unreadable cache files must not add up to hours
                    let wait = match pol {
                        Policy::Core => 10_000,
                        Policy::Cache if sh.skipped.load(SeqCst) < 100 => 1_500,
                        Policy::Cache => 0,
                    };
                    match copy_file(&src, &dst, std::time::Duration::from_millis(wait)) {
                        Ok(Some(n)) => {
                            sh.files.fetch_add(1, SeqCst);
                            ui::FILES.fetch_add(1, SeqCst);
                            sh.bytes.fetch_add(n, SeqCst);
                        }
                        Ok(None) => {}
                        Err(e) => {
                            let _ = std::fs::remove_file(&dst);
                            refuse(sh, &src, e, pol)?;
                        }
                    }
                }
            }
            Job::Dir(src, dst, pol) => {
                std::fs::create_dir_all(&dst).map_err(|e| format!("{}: {e}", dst.display()))?;
                sh.dirs.fetch_add(1, SeqCst);
                let (mut jobs, mut batch) = (Vec::new(), Vec::new());
                let rd = match std::fs::read_dir(&src) {
                    Ok(rd) => rd,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                    Err(e) => return refuse(sh, &src, e, pol),
                };
                for e in rd {
                    if stopped()? {
                        return Ok(());
                    }
                    let (e, ft) = match e.and_then(|e| e.file_type().map(|t| (e, t))) {
                        Ok(x) => x,
                        Err(x) => {
                            refuse(sh, &src, x, pol)?;
                            continue;
                        }
                    };
                    let reparse = !ft.is_file() && !ft.is_dir() || ft.is_symlink() || (ft.is_dir() && std::fs::symlink_metadata(e.path()).map(|m| is_reparse(&m)).unwrap_or(true));
                    if reparse {
                        sh.links.fetch_add(1, SeqCst);
                    } else if ft.is_dir() {
                        jobs.push(Job::Dir(e.path(), dst.join(e.file_name()), pol));
                    } else if !is_tmp(&e.file_name()) {
                        batch.push((e.path(), dst.join(e.file_name())));
                        if batch.len() == 64 {
                            jobs.push(Job::Files(std::mem::take(&mut batch), pol));
                        }
                    }
                    if jobs.len() >= 32 {
                        push(sh, std::mem::take(&mut jobs));
                    }
                }
                if !batch.is_empty() {
                    jobs.push(Job::Files(batch, pol));
                }
                push(sh, jobs);
            }
        }
        Ok(())
    };
    std::thread::scope(|scope| {
        for _ in 0..16 {
            scope.spawn(|| loop {
                let job = {
                    let mut q = sh.queue.lock().unwrap();
                    loop {
                        if sh.stop.load(SeqCst) {
                            return;
                        }
                        if let Some(j) = q.pop() {
                            sh.busy.fetch_add(1, SeqCst);
                            break j;
                        }
                        if sh.busy.load(SeqCst) == 0 {
                            sh.cv.notify_all();
                            return;
                        }
                        q = sh.cv.wait_timeout(q, std::time::Duration::from_millis(50)).unwrap().0;
                    }
                };
                if let Err(e) = run(&sh, job) {
                    sh.err.lock().unwrap().get_or_insert(e);
                    sh.stop.store(true, SeqCst);
                }
                sh.busy.fetch_sub(1, SeqCst);
                sh.cv.notify_all();
            });
        }
    });
    s.files += sh.files.load(SeqCst);
    s.dirs += sh.dirs.load(SeqCst);
    s.bytes += sh.bytes.load(SeqCst);
    s.skipped_links += sh.links.load(SeqCst);
    s.skipped += sh.skipped.load(SeqCst);
    s.skipped_names.extend(sh.names.into_inner().unwrap());
    match sh.err.into_inner().unwrap() {
        Some(e) => Err(e),
        None => Ok(()),
    }
}
#[cfg(windows)]
fn is_reparse(md: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt as _;
    md.file_attributes() & 0x400 != 0 // FILE_ATTRIBUTE_REPARSE_POINT (junctions)
}
#[cfg(not(windows))]
fn is_reparse(_: &std::fs::Metadata) -> bool {
    false
}

fn abs_dir(v: Option<&Value>) -> Option<PathBuf> {
    let s = v?.as_str()?;
    let p = PathBuf::from(s);
    (p.is_absolute() && p.is_dir()).then_some(p)
}

/// The Rust history-location.json for the Electron store: its own config (root / a move that never ran) when that folder
/// exists, else the Electron userData itself (history-location's default root). Other keys (retention) are kept.
fn history_config(from: &Path) -> Option<Value> {
    let cfg = penny_core::history_location::read_config(&from.to_string_lossy()).filter(|v| v.is_object());
    let get = |k: &str| cfg.as_ref().and_then(|c| c.get(k));
    let has_store = |p: &Path| p.join(penny_core::history_location::SUB).is_dir();
    let root = match (abs_dir(get("root")), abs_dir(get("pendingMoveFrom"))) {
        // a pending move that never ran: the bars are still in the old folder
        (r, Some(p)) if has_store(&p) && !r.as_deref().is_some_and(has_store) => Some(p),
        (Some(r), _) => Some(r),
        _ => has_store(from).then(|| from.to_path_buf()),
    }?;
    let mut m = Map::new();
    m.insert("root".into(), json!(root.to_string_lossy()));
    if let Some(Value::Object(c)) = &cfg {
        for (k, v) in c {
            if k != "root" && k != "pendingMoveFrom" {
                m.insert(k.clone(), v.clone());
            }
        }
    }
    Some(Value::Object(m))
}

fn name_of(target: &Path) -> String {
    target.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}
/// Our temp folders beside the profile.
fn temps(target: &Path) -> Vec<PathBuf> {
    let pre = format!("{}.import-", name_of(target));
    let Some(rd) = target.parent().and_then(|p| std::fs::read_dir(p).ok()) else { return Vec::new() };
    rd.flatten().filter(|e| e.file_name().to_string_lossy().starts_with(&pre) && e.path().is_dir()).map(|e| e.path()).collect()
}
fn now_ms() -> u64 {
    ms(std::time::SystemTime::now())
}
fn ms(t: std::time::SystemTime) -> u64 {
    t.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}
/// A finished temp folder of an earlier try, when the Electron profile was not used since that copy started (a start of the
/// Electron app creates `lockfile` / `instance.json`, which changes the folder's own time too).
fn finished(tmp: &Path, from: &Path) -> bool {
    let Some(m) = std::fs::read_to_string(tmp.join(MARKER)).ok().and_then(|s| serde_json::from_str::<Value>(&s).ok()) else { return false };
    let touched = app_mtime(from).into_iter().chain(std::fs::metadata(from).ok().and_then(|m| m.modified().ok())).max().map(ms).unwrap_or(u64::MAX);
    m.get("source").and_then(|v| v.as_str()) == Some(&*from.to_string_lossy()) && m.get("startedMs").and_then(|v| v.as_u64()).is_some_and(|t| touched < t)
}

/// One try: finish an interrupted move, or place an earlier finished copy, or copy now.
fn attempt(from: Option<&Path>, target: &Path) -> Result<String, String> {
    if target.join(JOURNAL).exists() {
        if let Some((tmp, entries)) = read_journal(target).filter(|(t, _)| t.join(MARKER).is_file()) {
            log("profile import: finishing an interrupted import");
            ui::STAGE.store(1, SeqCst);
            move_entries(&tmp, target, &entries)?;
            return Ok("interrupted import finished".into());
        }
        // the temp folder is gone: what was moved is all there is
        std::fs::remove_file(target.join(JOURNAL)).map_err(|e| format!("{JOURNAL}: {e}"))?;
        if marker_done(target) {
            temps(target).iter().for_each(|t| drop(std::fs::remove_dir_all(t))); // ended right after the last move
        } else {
            log("profile import: the folder of an interrupted import is missing; going on with the files already moved");
        }
        return Ok("interrupted import, nothing left to move".into());
    }
    let from = from.ok_or("no Electron profile")?;
    log(&format!("profile import: from {} to {}", from.display(), target.display()));
    let mut ready = None;
    for t in temps(target) {
        if ready.is_none() && finished(&t, from) {
            log("profile import: using the finished copy of an earlier try");
            ready = Some(t);
        } else {
            let _ = std::fs::remove_dir_all(t); // died half way, or outdated
        }
    }
    let parent = target.parent().ok_or("userData has no parent folder")?;
    let (tmp, summary) = match ready {
        Some(t) => (t, "earlier copy".to_string()),
        None => {
            let tmp = parent.join(format!("{}.import-{}", name_of(target), std::process::id()));
            match build(from, target, &tmp) {
                Ok(s) => (tmp, s),
                Err(e) => {
                    let _ = std::fs::remove_dir_all(&tmp);
                    return Err(e);
                }
            }
        }
    };
    ui::STAGE.store(1, SeqCst);
    place(&tmp, target)?; // a failure keeps the finished copy for the next try
    let _ = std::fs::remove_dir_all(&tmp);
    Ok(summary)
}

/// The store folder lies in an Electron profile (the app's default place), not in a folder the user chose.
fn default_place(root: &Path, from: &Path) -> bool {
    let same = |a: &Path, b: &Path| match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    };
    let appdata = std::env::var_os("APPDATA").map(PathBuf::from);
    same(root, from) || ["penny-chart-private-test", "penny-chart", "openalgo-desktop"].iter().any(|n| appdata.as_ref().is_some_and(|a| same(root, &a.join(n))))
}
fn free_space(dir: &Path) -> Option<u64> {
    if let Some(n) = test_number("PENNY_IMPORT_FREE_BYTES") {
        return Some(n);
    }
    #[cfg(windows)]
    return crate::win32::free_space(dir);
    #[cfg(not(windows))]
    {
        let _ = dir;
        None
    }
}
/// (bytes, files) of a folder; stops early on the user's cancel.
fn dir_size(dir: &Path) -> std::io::Result<(u64, u64)> {
    let (mut b, mut n, mut todo) = (0, 0, vec![dir.to_path_buf()]);
    while let Some(d) = todo.pop() {
        for e in std::fs::read_dir(d)? {
            let e = e?;
            let m = e.metadata()?;
            if m.is_dir() && !is_reparse(&m) {
                todo.push(e.path());
            } else if m.is_file() {
                b += m.len().div_ceil(4096) * 4096;
                n += 1;
            }
        }
        if ui::CANCEL.load(SeqCst) {
            break;
        }
    }
    Ok((b, n))
}
/// Copies the bar store into `tmp`. Ok(false) = it stays where it is (no room, unreadable file), nothing of it is left in `tmp`.
fn copy_store(src: &Path, tmp: &Path, s: &mut Stats) -> Result<bool, String> {
    let (size, files) = match dir_size(src) {
        Ok(x) => x,
        Err(e) => {
            log(&format!("profile import: chart data cannot be measured ({e})"));
            return Ok(false);
        }
    };
    let free = free_space(tmp).unwrap_or(0);
    log(&format!("profile import: chart data {} MB in {files} files, free {} MB", size >> 20, free >> 20));
    if free < size.saturating_add(SPARE) {
        log("profile import: not enough free space (size + 5 GB) to copy the chart data");
        return Ok(false);
    }
    let dst = tmp.join(STORE);
    let mut own = Stats::default();
    match copy_dirs(vec![(src.to_path_buf(), dst.clone(), Policy::Core)], &mut own) {
        Ok(()) => {
            s.files += own.files;
            s.dirs += own.dirs;
            s.bytes += own.bytes;
            s.skipped_links += own.skipped_links;
            Ok(true)
        }
        Err(e) if e == CANCELLED => Err(e),
        Err(e) => {
            log(&format!("profile import: chart data not copied: {e}"));
            std::fs::remove_dir_all(&dst).map_err(|e| format!("{STORE}: {e}"))?;
            Ok(false)
        }
    }
}

/// Builds the imported profile in `tmp` (the Electron folder is only read).
/// Chromium's localStorage text: one byte for the encoding (0 = UTF-16LE, 1 = Latin-1), then the text.
fn page_text(b: &[u8]) -> Option<String> {
    let (enc, b) = b.split_first()?;
    match enc {
        0 => Some(String::from_utf16_lossy(&b.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect::<Vec<_>>())),
        1 => Some(b.iter().map(|c| *c as char).collect()),
        _ => None,
    }
}
/// localStorage of the `file://` pages of the Electron app. `work` = an empty folder for a copy (LevelDB writes when it opens).
fn page_storage(from: &Path, work: &Path) -> Result<Map<String, Value>, String> {
    use rusty_leveldb::{LdbIterator, Options, DB};
    let src = from.join("Local Storage").join("leveldb");
    let mut out = Map::new();
    if !src.join("CURRENT").is_file() {
        return Ok(out);
    }
    std::fs::create_dir_all(work).map_err(|e| e.to_string())?;
    for e in std::fs::read_dir(&src).map_err(|e| e.to_string())?.flatten() {
        if e.file_name() != "LOCK" && e.path().is_file() {
            std::fs::copy(e.path(), work.join(e.file_name())).map_err(|x| format!("{}: {x}", e.file_name().to_string_lossy()))?;
        }
    }
    let mut db = DB::open(work, Options { create_if_missing: false, ..Options::default() }).map_err(|e| e.to_string())?;
    let mut it = db.new_iter().map_err(|e| e.to_string())?;
    const PREFIX: &[u8] = b"_file://\0";
    while let Some((k, v)) = it.next() {
        if let Some(k) = k.strip_prefix(PREFIX) {
            if let (Some(k), Some(v)) = (page_text(k), page_text(&v)) {
                out.insert(k, Value::String(v));
            }
        }
    }
    drop(it);
    let _ = db.close();
    Ok(out)
}
fn import_page_storage(from: &Path, tmp: &Path) -> Value {
    let work = tmp.join("page-storage.tmp");
    let r = page_storage(from, &work).and_then(|m| {
        if !m.is_empty() {
            std::fs::write(tmp.join(PAGE_STORAGE), serde_json::to_string(&m).unwrap_or_default()).map_err(|e| e.to_string())?;
        }
        Ok(m.len())
    });
    let _ = std::fs::remove_dir_all(&work);
    match r {
        Ok(n) => {
            log(&format!("profile import: {n} page storage keys"));
            json!(n)
        }
        // never stops the import: the rest of the profile is worth having
        Err(e) => {
            log(&format!("profile import: page storage not read: {e}"));
            json!({"error": e})
        }
    }
}

fn build(from: &Path, target: &Path, tmp: &Path) -> Result<String, String> {
    let started = now_ms();
    std::fs::create_dir_all(tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
    let mut s = Stats::default();
    let mut top_files = Vec::new();
    let mut entries: Vec<_> = std::fs::read_dir(from).map_err(|e| format!("{}: {e}", from.display()))?.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    let mut dirs = Vec::new();
    for e in entries {
        let n = e.file_name().to_string_lossy().into_owned();
        if skip_name(&n) || is_tmp(&e.file_name()) {
            continue;
        }
        let md = match std::fs::symlink_metadata(e.path()) {
            Ok(m) => m,
            Err(x) if x.kind() == std::io::ErrorKind::NotFound && !e.path().exists() => continue,
            Err(x) => return Err(format!("{n}: {x}")),
        };
        let pol = if is_core(&n, md.is_dir()) { Policy::Core } else { Policy::Cache };
        if md.file_type().is_symlink() || is_reparse(&md) {
            s.skipped_links += 1;
        } else if md.is_dir() {
            dirs.push((e.path(), tmp.join(&n), pol));
        } else {
            match copy_file(&e.path(), &tmp.join(&n), std::time::Duration::from_secs(if pol == Policy::Core { 10 } else { 2 })) {
                Ok(Some(b)) => {
                    s.bytes += b;
                    s.files += 1;
                    ui::FILES.fetch_add(1, SeqCst);
                    top_files.push(n);
                }
                Ok(None) => {}
                Err(x) if pol == Policy::Core || disk_full(&x) => return Err(format!("{n}: {x}")),
                Err(x) => {
                    let _ = std::fs::remove_file(tmp.join(&n));
                    s.skipped += 1;
                    s.skipped_names.push(format!("{n}: {x}"));
                }
            }
        }
        if ui::CANCEL.load(SeqCst) {
            return Err(CANCELLED.into());
        }
    }
    copy_dirs(dirs, &mut s)?;
    log(&format!("profile import: copied {} files, {} folders, {} MB ({} links skipped, {} unreadable files skipped)", s.files, s.dirs, s.bytes / 1_048_576, s.skipped_links, s.skipped));
    for n in &s.skipped_names {
        log(&format!("profile import: skipped {n}"));
    }
    // secrets live in top-level JSON / *.dpapi files (tools/import-electron-profile.cjs)
    let mut keys = Keys { from: from.to_path_buf(), key: None };
    let mut conv_files = Vec::new();
    for n in &top_files {
        let f = tmp.join(n);
        let lower = n.to_ascii_lowercase();
        let mut st = (0u64, 0u64);
        if lower.ends_with(".dpapi") {
            let b = std::fs::read(&f).map_err(|e| format!("{n}: {e}"))?;
            if is_v10(&b) {
                match rewrap(&mut keys, &b) {
                    Ok(o) => {
                        std::fs::write(&f, o).map_err(|e| format!("{n}: {e}"))?;
                        st.0 += 1;
                    }
                    Err(true) => return Err(keys.get().err().unwrap_or_default()),
                    Err(false) => st.1 += 1,
                }
            }
        } else if lower.ends_with(".json") {
            let Ok(text) = std::fs::read_to_string(&f) else { continue };
            if let Some(next) = convert_text(&mut keys, &text, &mut st)? {
                let t = f.with_extension("json.tmp");
                std::fs::write(&t, next).map_err(|e| format!("{n}: {e}"))?;
                rename_wait(&t, &f).map_err(|e| format!("{n}: {e}"))?;
            }
        }
        if st.0 + st.1 > 0 {
            s.converted += st.0;
            s.failed += st.1;
            conv_files.push(if st.1 > 0 { format!("{n} {} (failed {})", st.0, st.1) } else { format!("{n} {}", st.0) });
        }
    }
    log(&format!("profile import: secrets re-encrypted {}, failed {} [{}]", s.converted, s.failed, conv_files.join(", ")));
    let mut hist = history_config(from);
    let mut copied = false;
    match &mut hist {
        Some(h) => {
            let root = PathBuf::from(h["root"].as_str().unwrap_or(""));
            if default_place(&root, from) {
                copied = copy_store(&root.join(STORE), tmp, &mut s)?;
            }
            if copied {
                h["root"] = json!(target.to_string_lossy());
                log(&format!("profile import: chart data copied from {}", root.display()));
            } else {
                log(&format!("profile import: chart data stays at {} (not copied)", root.display()));
            }
            std::fs::write(tmp.join("history-location.json"), serde_json::to_string_pretty(h).unwrap_or_default()).map_err(|e| format!("history-location.json: {e}"))?;
        }
        None => log("profile import: no chart data store in the Electron profile"),
    }
    let pages = import_page_storage(from, tmp);
    let marker = json!({
        "source": from.to_string_lossy(), "time": crate::mods::ai_common::now_iso(), "status": "ok", "startedMs": started,
        "files": s.files, "bytes": s.bytes, "secrets": s.converted, "secretsFailed": s.failed,
        "skipped": s.skipped, "skippedFiles": s.skipped_names,
        "historyRoot": hist.as_ref().and_then(|h| h.get("root").cloned()).unwrap_or(Value::Null), "historyCopied": copied, "pageStorage": pages,
    });
    std::fs::write(tmp.join(MARKER), serde_json::to_string_pretty(&marker).unwrap_or_default()).map_err(|e| format!("{MARKER}: {e}"))?;
    Ok(format!("{} files, {} secrets, {} failed, {} skipped", s.files, s.converted, s.failed, s.skipped))
}

/// `rename`, tried again for [`RENAME_WAIT`] while something (antivirus, indexer, backup) holds a file in the folder open.
fn rename_wait(a: &Path, b: &Path) -> Result<(), String> {
    let t0 = std::time::Instant::now();
    loop {
        match std::fs::rename(a, b) {
            Ok(()) => return Ok(()),
            Err(e) if matches!(e.raw_os_error(), Some(5 | 32 | 33)) && t0.elapsed() < RENAME_WAIT => {
                if ui::CANCEL.load(SeqCst) {
                    return Err(CANCELLED.into());
                }
                std::thread::sleep(std::time::Duration::from_millis(300));
            }
            Err(e) => return Err(e.to_string()),
        }
    }
}

fn read_journal(target: &Path) -> Option<(PathBuf, Vec<String>)> {
    let v: Value = serde_json::from_str(&std::fs::read_to_string(target.join(JOURNAL)).ok()?).ok()?;
    let name = v.get("tmp")?.as_str()?;
    // only our own folder beside the profile
    let tmp = temps(target).into_iter().find(|t| t.file_name().is_some_and(|n| n.to_string_lossy() == name))?;
    Some((tmp, v.get("entries")?.as_array()?.iter().filter_map(|e| e.as_str().map(String::from)).collect()))
}

/// Moves the built profile into place: one rename when the Rust userData does not exist, else entry by entry into the
/// (app-data-free) folder with a journal, the marker last.
fn place(tmp: &Path, target: &Path) -> Result<(), String> {
    if !target.exists() {
        return rename_wait(tmp, target).map_err(|e| if e == CANCELLED { e } else { format!("rename into place: {e}") });
    }
    if !rust_profile_empty(target) || marker_done(target) {
        return Err("the Rust profile got data while importing; import dropped".into());
    }
    let mut entries: Vec<String> = std::fs::read_dir(tmp).map_err(|e| e.to_string())?.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    entries.retain(|n| {
        let kept = n != MARKER && target.join(n).exists();
        if kept {
            log(&format!("profile import: kept the existing {n}"));
        }
        n != MARKER && !kept
    });
    entries.sort();
    let name = tmp.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    // written whole before the first move
    let (j, t) = (target.join(JOURNAL), target.join(format!("{JOURNAL}.log")));
    std::fs::write(&t, json!({"tmp": name, "entries": entries}).to_string()).map_err(|e| format!("{JOURNAL}: {e}"))?;
    rename_wait(&t, &j).map_err(|e| format!("{JOURNAL}: {e}"))?;
    move_entries(tmp, target, &entries)
}
fn move_entries(tmp: &Path, target: &Path, entries: &[String]) -> Result<(), String> {
    for n in entries {
        let (a, b) = (tmp.join(n), target.join(n));
        if a.exists() && !b.exists() {
            rename_wait(&a, &b).map_err(|e| if e == CANCELLED { e } else { format!("move {n}: {e}") })?;
        }
    }
    // the installer's chart folder question is answered by the imported history-location.json
    if target.join("history-location.json").exists() {
        let _ = std::fs::remove_file(target.join("history-location.choice"));
    }
    if target.join(MARKER).exists() {
        let _ = std::fs::remove_file(target.join(MARKER)); // an old "failed" one
    }
    rename_wait(&tmp.join(MARKER), &target.join(MARKER)).map_err(|e| format!("move {MARKER}: {e}"))?;
    std::fs::remove_file(target.join(JOURNAL)).map_err(|e| format!("{JOURNAL}: {e}"))?;
    let _ = std::fs::remove_dir_all(tmp);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn b64_text() {
        assert!(is_b64_text("enc:djEwAAAAAAAAAAAAAAAAAAAAAAAAAAAA"));
        assert!(!is_b64_text("short"));
        assert!(!is_b64_text("abc def ghi jkl mno pqr"));
    }
}

#[cfg(test)]
mod page_storage_tests {
    use super::*;
    #[test]
    fn reads_only_file_pages() {
        let base = std::env::temp_dir().join(format!("penny-ls-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let src = base.join("from").join("Local Storage").join("leveldb");
        std::fs::create_dir_all(&src).unwrap();
        let latin = |s: &str| [&[1u8][..], s.as_bytes()].concat();
        let wide = |s: &str| [vec![0u8], s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect()].concat();
        {
            let mut db = rusty_leveldb::DB::open(&src, rusty_leveldb::Options::default()).unwrap();
            let key = |o: &str, k: Vec<u8>| [b"_", o.as_bytes(), b"\0", &k].concat();
            db.put(&key("file://", latin("desktop.scripts.v1")), &wide("[\"한글 🐧\"]")).unwrap();
            db.put(&key("file://", wide("태그")), &latin("caf\u{e9}").iter().map(|b| *b).collect::<Vec<_>>()).unwrap();
            db.put(&key("file://", latin("gone")), &latin("x")).unwrap();
            db.delete(&key("file://", latin("gone"))).unwrap();
            db.put(&key("https://x.com", latin("other")), &latin("no")).unwrap();
            db.put(b"META:file://", b"m").unwrap();
            db.close().unwrap();
        }
        let m = page_storage(&base.join("from"), &base.join("work")).unwrap();
        assert_eq!(m.len(), 2);
        assert_eq!(m["desktop.scripts.v1"], "[\"한글 🐧\"]");
        assert!(m.contains_key("태그"));
        assert!(page_storage(&base.join("none"), &base.join("work2")).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&base);
    }
    /// A profile imported by 4.0.0 - 4.0.2 gets the page storage once, whatever happened to its marker since.
    #[test]
    fn late_import() {
        let base = std::env::temp_dir().join(format!("penny-late-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let from = base.join("from");
        let src = from.join("Local Storage").join("leveldb");
        std::fs::create_dir_all(&src).unwrap();
        let mut db = rusty_leveldb::DB::open(&src, rusty_leveldb::Options::default()).unwrap();
        db.put(b"_file://\0\x01desktop.scripts.v1", b"\x01[]").unwrap();
        db.close().unwrap();
        drop(db);
        let run = |name: &str, marker: Value| {
            let t = base.join(name);
            std::fs::create_dir_all(&t).unwrap();
            std::fs::write(t.join("watchlist.json"), "{}").unwrap();
            std::fs::write(t.join(MARKER), marker.to_string()).unwrap();
            late_page_storage(&t);
            let m: Value = serde_json::from_str(&std::fs::read_to_string(t.join(MARKER)).unwrap()).unwrap();
            (t.join(PAGE_STORAGE).is_file(), m["pageStorage"].clone(), t)
        };
        let src = from.to_string_lossy().into_owned();
        let (got, n, t) = run("from-400", json!({"status": "ok", "source": src}));
        assert_eq!((got, n), (true, json!(1)));
        std::fs::remove_file(t.join(PAGE_STORAGE)).unwrap();
        late_page_storage(&t); // only once
        assert!(!t.join(PAGE_STORAGE).exists());
        assert!(!run("from-403", json!({"status": "ok", "source": src, "pageStorage": 0})).0);
        assert!(!run("chosen-empty", json!({"status": "empty", "source": src})).0);
        let _ = std::fs::remove_dir_all(&base);
    }
    /// PENNY_LS_REAL=<Electron userData>: counts only, nothing of the content.
    #[test]
    fn real_profile_counts() {
        let Some(p) = std::env::var_os("PENNY_LS_REAL") else { return };
        let work = std::env::temp_dir().join(format!("penny-ls-real-{}", std::process::id()));
        let m = page_storage(Path::new(&p), &work).unwrap();
        let _ = std::fs::remove_dir_all(&work);
        println!("{} keys, {} chars, scripts {}, workspaces {}", m.len(), m.values().map(|v| v.as_str().unwrap().len()).sum::<usize>(), m.contains_key("desktop.scripts.v1"), m.contains_key("desktop.workspaces.v1"));
        assert!(!m.is_empty());
    }
}
