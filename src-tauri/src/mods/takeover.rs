//! Port of `takeover.cjs` (a new launch takes over from a running copy of another version). The JS module is not called by
//! main.cjs (it uses requestSingleInstanceLock + the `second-instance` version check); the port keeps it for main.rs:
//! [`run`] = `run()`: same version running (instance.json, pid alive) -> exit; else wait up to 7 s for the single-instance
//! lock to become free (an old copy quits by itself) -> relaunch; else ask, close other Penny Chart / OpenAlgo / TossDesk
//! processes (same PowerShell script) and relaunch if the lock is free. Also the instance.json marker main.cjs writes:
//! [`write_marker`] at start, [`remove_marker`] at will-quit, [`same_version_running`].
//! "Lock free" = the single-instance plugin's mutex `<identifier>-sim` does not exist (the plugin offers no try-lock).
use serde_json::{json, Value};
use std::path::Path;

fn marker(user_data: &Path) -> std::path::PathBuf {
    user_data.join("instance.json")
}
/// main.cjs: `instance.json` = `{"pid":..,"version":".."}`
pub fn write_marker(user_data: &Path, version: &str) {
    let _ = std::fs::write(marker(user_data), json!({"pid": std::process::id(), "version": version}).to_string());
}
/// main.cjs will-quit: remove it if it is ours.
pub fn remove_marker(user_data: &Path) {
    let m: Value = std::fs::read_to_string(marker(user_data)).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(Value::Null);
    if m.get("pid").and_then(|v| v.as_u64()) == Some(std::process::id() as u64) {
        let _ = std::fs::remove_file(marker(user_data));
    }
}
fn pid_alive(pid: u32) -> bool {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
        match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            Ok(h) => {
                let _ = CloseHandle(h);
                true
            }
            Err(_) => false,
        }
    }
    #[cfg(not(windows))]
    {
        let _ = pid;
        false
    }
}
/// The running copy has this version and its process exists.
pub fn same_version_running(user_data: &Path, version: &str) -> bool {
    let m: Value = std::fs::read_to_string(marker(user_data)).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(Value::Null);
    m.get("version").and_then(|v| v.as_str()) == Some(version) && m.get("pid").and_then(|v| v.as_u64()).is_some_and(|p| pid_alive(p as u32))
}
/// The single-instance lock is free (no other copy holds the plugin's mutex).
pub fn lock_free(identifier: &str) -> bool {
    #[cfg(windows)]
    unsafe {
        use windows::core::PCWSTR;
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::Threading::{OpenMutexW, SYNCHRONIZATION_SYNCHRONIZE};
        let name: Vec<u16> = format!("{identifier}-sim").encode_utf16().chain(Some(0)).collect();
        match OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, false, PCWSTR(name.as_ptr())) {
            Ok(h) => {
                let _ = CloseHandle(h);
                false
            }
            Err(_) => true,
        }
    }
    #[cfg(not(windows))]
    {
        let _ = identifier;
        true
    }
}
/// `closeOtherCopies()`
pub fn close_other_copies() {
    let script = format!("$me={}; Get-CimInstance Win32_Process | Where-Object {{ $_.ProcessId -ne $me -and $_.CommandLine -and $_.CommandLine -notmatch '--type=' -and ( ($_.Name -eq 'electron.exe' -and $_.CommandLine -match 'Penny Chart|openalgo-desktop|TossDesk') -or ($_.ExecutablePath -match 'Penny Chart|OpenAlgo Desktop|TossDesk') ) }} | ForEach-Object {{ taskkill /PID $_.ProcessId /T /F | Out-Null }}", std::process::id());
    let mut cmd = std::process::Command::new("powershell.exe");
    cmd.args(["-NoProfile", "-NonInteractive", "-Command", &script]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        cmd.creation_flags(0x0800_0000);
    }
    if let Ok(mut child) = cmd.spawn() {
        let start = std::time::Instant::now();
        while start.elapsed() < std::time::Duration::from_secs(15) {
            if let Ok(Some(_)) = child.try_wait() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        let _ = child.kill();
    }
}

/// What [`run`] decided.
#[derive(Debug, PartialEq)]
pub enum Outcome {
    /// `app.exit(0)` (same version already running, or the user cancelled / the lock stayed taken)
    Exit,
    /// `app.relaunch(); app.exit(0)`
    Restart,
}

/// `run()`. `ask` shows the question (buttons start / cancel) and returns the button index.
pub async fn run(user_data: &Path, version: &str, identifier: &str, ask: impl FnOnce() -> usize) -> Outcome {
    if same_version_running(user_data, version) {
        return Outcome::Exit;
    }
    for _ in 0..14 {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        if lock_free(identifier) {
            return Outcome::Restart;
        }
    }
    if ask() == 0 {
        let _ = tokio::task::spawn_blocking(close_other_copies).await;
        tokio::time::sleep(std::time::Duration::from_millis(2500)).await;
        if lock_free(identifier) {
            return Outcome::Restart;
        }
    }
    Outcome::Exit
}

/// The question's texts: (start, cancel, message, detail).
pub fn texts() -> (String, String, String, String) {
    let l = super::main_locale::l;
    (l("en103.main.takeover.start"), l("en103.main.takeover.cancel"), l("en103.main.takeover.running"), l("en103.main.takeover.detail"))
}
