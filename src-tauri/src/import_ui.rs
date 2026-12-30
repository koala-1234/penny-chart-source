//! Native windows of the first-run import (profile_import.rs), which runs before Tauri exists: questions and the progress
//! window are Windows task dialogs (the same control the app's later message boxes use), Korean on a Korean Windows, else
//! English. `splash.rs` cannot be used here (it needs the host). No JS counterpart.
//! `TaskDialogIndirect` is looked up at run time: only comctl32 v6 has it (the exe's manifest asks for v6; test binaries do not).
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};

/// Files copied so far (shown in the progress window).
pub static FILES: AtomicU64 = AtomicU64::new(0);
/// The user pressed "stop and quit" in the progress window.
pub static CANCEL: AtomicBool = AtomicBool::new(false);
/// 0 = copying, 1 = moving the finished profile into place.
pub static STAGE: AtomicU64 = AtomicU64::new(0);
static DONE: AtomicBool = AtomicBool::new(false);

pub fn korean() -> bool {
    #[cfg(windows)]
    unsafe {
        return windows::Win32::Globalization::GetUserDefaultUILanguage() & 0x3ff == 0x12;
    }
    #[cfg(not(windows))]
    false
}
pub fn tr(ko: &str, en: &str) -> String {
    if korean() { ko } else { en }.to_string()
}

#[cfg(windows)]
mod imp {
    use super::*;
    use windows::core::{s, w, HRESULT, HSTRING, PCWSTR};
    use windows::Win32::Foundation::{HWND, LPARAM, S_FALSE, S_OK, WPARAM};
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    use windows::Win32::UI::Controls::*;
    use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, SendMessageW, MB_ICONWARNING, MB_OK};

    type Indirect = unsafe extern "system" fn(*const TASKDIALOGCONFIG, *mut i32, *mut i32, *mut i32) -> HRESULT;
    fn indirect() -> Option<Indirect> {
        unsafe {
            let h = LoadLibraryW(w!("comctl32.dll")).ok()?;
            let f = GetProcAddress(h, s!("TaskDialogIndirect"))?;
            Some(std::mem::transmute::<unsafe extern "system" fn() -> isize, Indirect>(f))
        }
    }
    const FIRST: i32 = 100;

    /// Question with custom buttons; returns the button index (`cancel` for Esc / the close box / no task dialog).
    pub fn ask(main: &str, body: &str, buttons: &[String], cancel: usize) -> usize {
        let (title, main, body) = (HSTRING::from("Penny Chart"), HSTRING::from(main), HSTRING::from(body));
        let names: Vec<HSTRING> = buttons.iter().map(HSTRING::from).collect();
        let bs: Vec<TASKDIALOG_BUTTON> = names.iter().enumerate().map(|(i, n)| TASKDIALOG_BUTTON { nButtonID: FIRST + i as i32, pszButtonText: PCWSTR(n.as_ptr()) }).collect();
        let cfg = TASKDIALOGCONFIG {
            cbSize: std::mem::size_of::<TASKDIALOGCONFIG>() as u32,
            dwFlags: TDF_ALLOW_DIALOG_CANCELLATION,
            pszWindowTitle: PCWSTR(title.as_ptr()),
            Anonymous1: TASKDIALOGCONFIG_0 { pszMainIcon: TD_WARNING_ICON },
            pszMainInstruction: PCWSTR(main.as_ptr()),
            pszContent: PCWSTR(body.as_ptr()),
            cButtons: bs.len() as u32,
            pButtons: bs.as_ptr(),
            nDefaultButton: FIRST,
            ..Default::default()
        };
        unsafe {
            if let Some(f) = indirect() {
                let mut pressed = 0;
                if f(&cfg, &mut pressed, std::ptr::null_mut(), std::ptr::null_mut()).is_ok() {
                    let i = pressed - FIRST;
                    return if i >= 0 && (i as usize) < buttons.len() { i as usize } else { cancel };
                }
            }
            let text = HSTRING::from(format!("{main}\n\n{body}"));
            MessageBoxW(None, &text, &title, MB_OK | MB_ICONWARNING);
        }
        cancel
    }

    fn text() -> String {
        if CANCEL.load(SeqCst) {
            return tr("중단하고 정리하는 중입니다…", "Stopping and cleaning up…");
        }
        let n = FILES.load(SeqCst).to_string();
        let mut k = String::new();
        for (i, c) in n.chars().enumerate() {
            if i > 0 && (n.len() - i) % 3 == 0 {
                k.push(',');
            }
            k.push(c);
        }
        let step = if STAGE.load(SeqCst) == 1 {
            tr("마무리하는 중입니다…", "Finishing…")
        } else {
            tr(&format!("복사한 파일 {k}개"), &format!("{k} files copied"))
        };
        step + &tr("\n\n처음 한 번만 합니다. 자료가 많으면 몇 분 걸릴 수 있습니다. 이전 버전의 자료는 바뀌지 않습니다.",
            "\n\nThis happens once. It can take a few minutes with a lot of data. The previous version's data is not changed.")
    }
    unsafe extern "system" fn callback(hwnd: HWND, msg: TASKDIALOG_NOTIFICATIONS, w: WPARAM, _l: LPARAM, _d: isize) -> HRESULT {
        match msg {
            TDN_CREATED => {
                SendMessageW(hwnd, TDM_SET_PROGRESS_BAR_MARQUEE.0 as u32, Some(WPARAM(1)), Some(LPARAM(0)));
            }
            TDN_TIMER => {
                if DONE.load(SeqCst) {
                    SendMessageW(hwnd, TDM_CLICK_BUTTON.0 as u32, Some(WPARAM(FIRST as usize)), None);
                } else {
                    let t = HSTRING::from(text());
                    SendMessageW(hwnd, TDM_UPDATE_ELEMENT_TEXT.0 as u32, Some(WPARAM(TDE_CONTENT.0 as usize)), Some(LPARAM(t.as_ptr() as isize)));
                }
            }
            TDN_BUTTON_CLICKED if !DONE.load(SeqCst) => {
                // stop: the window stays until the copy has stopped and the temp folder is gone
                let _ = w;
                CANCEL.store(true, SeqCst);
                SendMessageW(hwnd, TDM_ENABLE_BUTTON.0 as u32, Some(WPARAM(FIRST as usize)), Some(LPARAM(0)));
                return S_FALSE;
            }
            _ => {}
        }
        S_OK
    }
    /// The progress window's own message loop; returns when [`Progress`] is dropped.
    pub fn progress() {
        let title = HSTRING::from("Penny Chart");
        let main = HSTRING::from(tr("이전 자료를 가져오는 중", "Importing your previous data"));
        let body = HSTRING::from(text() + "\n ");
        let stop = HSTRING::from(tr("중단하고 종료", "Stop and quit"));
        let b = [TASKDIALOG_BUTTON { nButtonID: FIRST, pszButtonText: PCWSTR(stop.as_ptr()) }];
        let cfg = TASKDIALOGCONFIG {
            cbSize: std::mem::size_of::<TASKDIALOGCONFIG>() as u32,
            dwFlags: TDF_SHOW_MARQUEE_PROGRESS_BAR | TDF_CALLBACK_TIMER | TDF_CAN_BE_MINIMIZED,
            pszWindowTitle: PCWSTR(title.as_ptr()),
            pszMainInstruction: PCWSTR(main.as_ptr()),
            pszContent: PCWSTR(body.as_ptr()),
            cButtons: 1,
            pButtons: b.as_ptr(),
            pfCallback: Some(callback),
            ..Default::default()
        };
        if let Some(f) = indirect() {
            let _ = unsafe { f(&cfg, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut()) };
        }
    }
}
#[cfg(not(windows))]
mod imp {
    pub fn ask(_: &str, _: &str, _: &[String], cancel: usize) -> usize {
        cancel
    }
    pub fn progress() {}
}
pub use imp::ask;

/// The small "importing" window, open while this value lives.
pub struct Progress(Option<std::thread::JoinHandle<()>>);
pub fn progress() -> Progress {
    for a in [&DONE, &CANCEL] {
        a.store(false, SeqCst);
    }
    FILES.store(0, SeqCst);
    STAGE.store(0, SeqCst);
    Progress(Some(std::thread::spawn(imp::progress)))
}
impl Drop for Progress {
    fn drop(&mut self) {
        DONE.store(true, SeqCst);
        if let Some(t) = self.0.take() {
            let _ = t.join();
        }
    }
}
