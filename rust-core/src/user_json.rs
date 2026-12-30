//! Reading the user's own JSON files (layouts, screen settings, broker settings...). Used by every reader that starts with
//! defaults when its file cannot be read and writes the whole file again later: without this, one unreadable character
//! silently replaced everything the user had saved.
//!
//! - `JSON.stringify` writes half of a cut emoji as a lone escape (`\ud83d`). JSON.parse reads it, serde_json refuses the
//!   whole file: such escapes are read as U+FFFD ([`parse`]).
//! - A file that still cannot be used is copied to `<name>.bad` (`.bad.1`, `.bad.2`... when one with other bytes exists)
//!   before the caller goes on with its defaults ([`read`], [`read_with`]).
//!
//! - A file that is there but cannot be read now (a virus scanner or a sync program holds it) is tried again for a moment.
//!   When it stays unreadable the reader still goes on with its defaults, but the file is remembered and
//!   [`before_replace`] (called by the shared write helpers) does not let those defaults take its place unseen.
//!
//! Known difference: the JS originals keep no `.bad` copy.
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

/// Lone surrogate escapes replaced by `\ufffd`; None when the text has none.
pub fn repair(text: &str) -> Option<String> {
    let b = text.as_bytes();
    let unit = |i: usize| -> Option<u16> {
        if b.get(i) != Some(&b'\\') || b.get(i + 1) != Some(&b'u') {
            return None;
        }
        let h = b.get(i + 2..i + 6).filter(|h| h.iter().all(u8::is_ascii_hexdigit))?;
        u16::from_str_radix(std::str::from_utf8(h).ok()?, 16).ok()
    };
    let (mut out, mut from, mut i) = (String::new(), 0, 0);
    while i < b.len() {
        if b[i] != b'\\' {
            i += 1;
            continue;
        }
        match unit(i) {
            Some(0xD800..=0xDBFF) if matches!(unit(i + 6), Some(0xDC00..=0xDFFF)) => i += 12,
            Some(0xD800..=0xDFFF) => {
                out.push_str(&text[from..i]);
                out.push_str("\\ufffd");
                i += 6;
                from = i;
            }
            Some(_) => i += 6,
            None => i += 2, // `\\`, `\"`, `\n`...: the next byte is no escape start
        }
    }
    if from == 0 {
        return None;
    }
    out.push_str(&text[from..]);
    Some(out)
}

/// `JSON.parse(text)`; lone surrogate escapes become U+FFFD. Like JSON.parse it refuses a leading BOM.
pub fn parse(text: &str) -> serde_json::Result<Value> {
    serde_json::from_str(text).or_else(|e| match repair(text) {
        Some(t) => serde_json::from_str(&t),
        None => Err(e),
    })
}

/// Copies an unusable file to the first free `.bad` name. None = nothing worth keeping, or the copy failed.
/// The same bytes are kept once, however often the file is read.
pub fn keep_bad(file: &Path) -> Option<PathBuf> {
    let bytes = std::fs::read(file).ok()?;
    if bytes.iter().all(|c| *c == 0 || c.is_ascii_whitespace()) {
        return None;
    }
    for n in 0..1000 {
        let mut name = file.as_os_str().to_os_string();
        name.push(if n == 0 { ".bad".to_string() } else { format!(".bad.{n}") });
        let to = PathBuf::from(name);
        match std::fs::read(&to) {
            Ok(old) if old == bytes => return Some(to),
            Ok(_) => continue,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return std::fs::write(&to, &bytes).ok().map(|_| to),
            Err(_) => continue,
        }
    }
    None
}

/// What is in a file that will be changed and written back.
pub enum Stored {
    Good(Value),
    /// no file yet
    Missing,
    /// read, but not JSON
    Bad,
    /// the file is there but could not be read: it must not be replaced
    Unreadable(String),
}

/// `fs.read`, tried again for a moment while another program holds the file.
pub fn read_bytes(file: &Path) -> std::io::Result<Vec<u8>> {
    let mut tries = 0;
    loop {
        match std::fs::read(file) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound && tries < 5 => {
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            r => return r,
        }
    }
}

pub fn stored(file: &Path) -> Stored {
    match read_bytes(file) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Stored::Missing,
        Err(e) => Stored::Unreadable(e.to_string()),
        Ok(b) => parse(&String::from_utf8_lossy(&b)).map_or(Stored::Bad, Stored::Good),
    }
}

/// Files whose last read failed although they exist: their readers hold defaults, not the user's values.
fn unread() -> MutexGuard<'static, BTreeSet<PathBuf>> {
    static S: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());
    S.lock().unwrap_or_else(|e| e.into_inner())
}

/// Called before a user file is replaced. Nothing to do for a file that was read normally. One that could not be read is
/// copied to `.bad` first; while that is not possible either, the write is refused.
pub fn before_replace(file: &Path) -> std::io::Result<()> {
    if !unread().contains(file) {
        return Ok(());
    }
    match read_bytes(file) {
        Ok(b) => {
            if keep_bad(file).is_none() && b.iter().any(|c| *c != 0 && !c.is_ascii_whitespace()) {
                return Err(std::io::Error::other(format!("{}: could not be read, and no copy could be made", file.display())));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    unread().remove(file);
    Ok(())
}

/// The file's value turned into `T` by `accept`; None = no file, or not usable (then a `.bad` copy is kept).
pub fn read_with<T>(file: &Path, accept: impl FnOnce(Value) -> Option<T>) -> Option<T> {
    let bytes = match read_bytes(file) {
        Ok(b) => b,
        Err(e) => {
            if e.kind() != std::io::ErrorKind::NotFound {
                unread().insert(file.to_path_buf());
            }
            return None;
        }
    };
    unread().remove(file);
    let v = parse(&String::from_utf8_lossy(&bytes)).ok().and_then(accept);
    if v.is_none() {
        keep_bad(file);
    }
    v
}

/// The parsed file; None = no file, or not JSON (then a `.bad` copy is kept).
pub fn read(file: &Path) -> Option<Value> {
    read_with(file, Some)
}

/// [`read`] for files that must hold an object.
pub fn read_object(file: &Path) -> Option<serde_json::Map<String, Value>> {
    read_with(file, |v| match v {
        Value::Object(m) => Some(m),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn lone_surrogates() {
        assert_eq!(parse(r#"{"a":"x\ud83d","b":"\udE00y"}"#).unwrap(), json!({"a": "x\u{fffd}", "b": "\u{fffd}y"}));
        // pairs, escaped backslashes and normal escapes stay
        assert_eq!(parse(r#"["\ud83d\ude00","\\ud83d","\\\ud83d","\u00e9\n"]"#).unwrap(), json!(["😀", "\\ud83d", "\\\u{fffd}", "é\n"]));
        assert_eq!(parse(r#"["\ud83d\ud83d\ude00"]"#).unwrap(), json!(["\u{fffd}😀"]));
        assert!(repair(r#"["\ud83d\ude00"]"#).is_none());
        for t in [r#"["\ud83d"#, r#"["\ud8"#, "[\"\\", r#"["\ud83d한"]x"#] {
            assert!(parse(t).is_err(), "{t}");
        }
        assert!(parse("\u{feff}[1]").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn held_files_are_not_replaced() {
        use std::os::windows::fs::OpenOptionsExt as _;
        let dir = std::env::temp_dir().join(format!("penny-user-json-held-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("x.json");
        assert!(matches!(stored(&f), Stored::Missing));
        std::fs::write(&f, "{\"key\":1}").unwrap();
        let held = std::fs::OpenOptions::new().read(true).share_mode(0).open(&f).unwrap();
        assert!(matches!(stored(&f), Stored::Unreadable(_)));
        assert!(read(&f).is_none() && before_replace(&f).is_err());
        drop(held);
        // free again, but the reader went on with defaults: what is there is kept before it is replaced
        before_replace(&f).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("x.json.bad")).unwrap(), "{\"key\":1}");
        assert!(matches!(stored(&f), Stored::Good(_)) && read(&f).is_some() && before_replace(&f).is_ok());
        // held only for a moment: simply read
        let held = std::fs::OpenOptions::new().read(true).share_mode(0).open(&f).unwrap();
        let t = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(30));
            drop(held);
        });
        assert!(read(&f).is_some());
        t.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bad_copies() {
        let dir = std::env::temp_dir().join(format!("penny-user-json-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("x.json");
        let names = || {
            let mut v: Vec<String> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
            v.sort();
            v
        };
        assert!(read(&f).is_none() && names().is_empty());
        std::fs::write(&f, "{\"a\":1").unwrap();
        assert!(read(&f).is_none() && read(&f).is_none());
        assert_eq!(names(), ["x.json", "x.json.bad"]);
        std::fs::write(&f, "[2]").unwrap();
        assert!(read_object(&f).is_none());
        assert_eq!(std::fs::read_to_string(dir.join("x.json.bad")).unwrap(), "{\"a\":1");
        assert_eq!(std::fs::read_to_string(dir.join("x.json.bad.1")).unwrap(), "[2]");
        std::fs::write(&f, "{\"n\":\"\\ud83d\"}").unwrap();
        assert!(read_object(&f).is_some());
        std::fs::write(&f, "\0\0").unwrap();
        assert!(read(&f).is_none());
        assert_eq!(names().len(), 3);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
