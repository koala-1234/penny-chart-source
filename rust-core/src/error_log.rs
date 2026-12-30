//! Port of error-log.cjs: the list behind error-log.json (record, same-error folding, 300-entry cap, atomic save, report text).
//! Electron parts (process events, IPC, clipboard, windows) and the localized head lines stay in the JS proxy.
use serde_json::{Map, Value};
use std::fs;
use std::path::PathBuf;

#[path = "logs_jsjson.rs"]
mod jsjson;

const MAX: usize = 300;
const SAME_WINDOW: f64 = 60e3;

fn is_word(c: char) -> bool { c.is_ascii_alphanumeric() || c == '_' }
/// JS \s
fn is_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | '\u{a0}' | '\u{1680}' | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}') || ('\u{2000}'..='\u{200a}').contains(&c)
}
/// case-insensitive ASCII prefix test at `at`; returns the char count of the needle when it matches
fn starts_ci(s: &[char], at: usize, needle: &str) -> bool {
    let n = needle.as_bytes(); // needles are ASCII: no allocation per position, this runs on every character
    at + n.len() <= s.len() && n.iter().enumerate().all(|(i, c)| s[at + i].to_ascii_lowercase() as u32 == *c as u32)
}

/// /([A-Za-z]:[\\/]+Users[\\/]+)[^\\/'"\s]+/gi -> '$1<user>'
fn hide_user(s: &[char]) -> Vec<char> {
    let slash = |c: char| c == '\\' || c == '/';
    let mut out = Vec::new();
    let mut i = 0;
    while i < s.len() {
        if s[i].is_ascii_alphabetic() && i + 1 < s.len() && s[i + 1] == ':' {
            let mut j = i + 2;
            let a = j;
            while j < s.len() && slash(s[j]) { j += 1; }
            if j > a && starts_ci(s, j, "users") {
                j += 5;
                let b = j;
                while j < s.len() && slash(s[j]) { j += 1; }
                if j > b {
                    let c = j;
                    while j < s.len() && !(slash(s[j]) || s[j] == '\'' || s[j] == '"' || is_space(s[j])) { j += 1; }
                    if j > c {
                        out.extend_from_slice(&s[i..c]);
                        out.extend("<user>".chars());
                        i = j;
                        continue;
                    }
                }
            }
        }
        out.push(s[i]);
        i += 1;
    }
    out
}

/// /((?:key|secret|token|password|passwd|authorization|bearer)["'\s:=]+)[^\s"',;]{6,}/gi -> '$1<hidden>'
fn hide_secret(s: &[char]) -> Vec<char> {
    const WORDS: [&str; 7] = ["key", "secret", "token", "password", "passwd", "authorization", "bearer"];
    let sep = |c: char| c == '"' || c == '\'' || is_space(c) || c == ':' || c == '=';
    let val = |c: char| !(is_space(c) || c == '"' || c == '\'' || c == ',' || c == ';');
    let mut out = Vec::new();
    let mut i = 0;
    'outer: while i < s.len() {
        // every word starts with one of these: skip the other characters without trying seven needles
        if !matches!(s[i].to_ascii_lowercase(), 'k' | 's' | 't' | 'p' | 'a' | 'b') { out.push(s[i]); i += 1; continue; }
        for w in WORDS {
            if starts_ci(s, i, w) {
                let p = i + w.len();
                let mut m = 0;
                while p + m < s.len() && sep(s[p + m]) { m += 1; }
                // the separator run backtracks: ':' and '=' can also start the value
                for l in (1..=m).rev() {
                    let mut n = 0;
                    while p + l + n < s.len() && val(s[p + l + n]) { n += 1; }
                    if n >= 6 {
                        out.extend_from_slice(&s[i..p + l]);
                        out.extend("<hidden>".chars());
                        i = p + l + n;
                        continue 'outer;
                    }
                }
            }
        }
        out.push(s[i]);
        i += 1;
    }
    out
}

/// /\b(sk|pk|xai|ghp|gho|AKIA)[-_A-Za-z0-9]{12,}/g -> '<hidden>'
fn hide_token(s: &[char]) -> Vec<char> {
    const PREFIX: [&str; 6] = ["sk", "pk", "xai", "ghp", "gho", "AKIA"];
    let mut out = Vec::new();
    let mut i = 0;
    'outer: while i < s.len() {
        if matches!(s[i], 's' | 'p' | 'x' | 'g' | 'A') && (i == 0 || !is_word(s[i - 1])) {
            for w in PREFIX {
                let wl = w.len();
                if i + wl <= s.len() && w.bytes().enumerate().all(|(k, c)| s[i + k] as u32 == c as u32) {
                    let p = i + wl;
                    let mut k = 0;
                    while p + k < s.len() && (s[p + k] == '-' || is_word(s[p + k])) { k += 1; }
                    if k >= 12 {
                        out.extend("<hidden>".chars());
                        i = p + k;
                        continue 'outer;
                    }
                }
            }
        }
        out.push(s[i]);
        i += 1;
    }
    out
}

/// The Windows user name and secrets never go into a report. `home` is os.homedir() ("" = none).
pub fn clean(text: &str, home: &str) -> String {
    let mut s = jsjson::slice_utf16(text, 4000);
    if !home.is_empty() {
        s = s.replace(home, "%USERPROFILE%").replace(&home.replace('\\', "/"), "%USERPROFILE%");
    }
    let v: Vec<char> = s.chars().collect();
    hide_token(&hide_secret(&hide_user(&v))).into_iter().collect()
}

#[derive(PartialEq, Debug)]
pub enum Recorded { Nothing, Folded, Added }

pub struct ErrorLog { file: PathBuf, home: String, list: Option<Vec<Value>> }

pub struct Entry<'a> {
    pub source: &'a str,
    /// Some only when the caller's source was a string: the JS compares the raw value with ===
    pub source_raw: Option<&'a str>,
    pub kind: &'a str, pub message: &'a str, pub stack: &'a str, pub page: &'a str,
    pub version: &'a str, pub now: f64,
}

impl ErrorLog {
    pub fn new(file: PathBuf, home: String) -> Self { ErrorLog { file, home, list: None } }

    fn load(&mut self) -> &mut Vec<Value> {
        if self.list.is_none() {
            let parsed = fs::read(&self.file).ok().and_then(|b| jsjson::parse(&String::from_utf8_lossy(&b)));
            self.list = Some(match parsed {
                Some(Value::Array(mut a)) => { let n = a.len(); if n > MAX { a.drain(..n - MAX); } a }
                _ => Vec::new(),
            });
        }
        self.list.as_mut().unwrap()
    }

    pub fn record(&mut self, e: &Entry) -> Recorded {
        let home = self.home.clone();
        let items = self.load();
        let msg = jsjson::slice_utf16(&clean(e.message, &home), 600);
        if msg.is_empty() { return Recorded::Nothing; }
        let same = e.source_raw.and_then(|src| items.iter_mut().rev().find(|x| {
            x.get("message").and_then(|m| m.as_str()) == Some(msg.as_str())
                && x.get("source").and_then(|m| m.as_str()) == Some(src)
                && x.get("last").and_then(|l| l.as_f64()).map(|l| e.now - l < SAME_WINDOW).unwrap_or(false)
        }));
        if let Some(x) = same {
            // (same.count||1)+1: a number counts up; odd values from a hand-edited file concatenate like JS "+"
            let next = match x.get("count") {
                Some(Value::Number(n)) if n.as_f64().map(|f| f != 0.0 && !f.is_nan()).unwrap_or(true) => Value::from(n.as_f64().unwrap_or(0.0) + 1.0),
                Some(v @ (Value::String(_) | Value::Array(_) | Value::Object(_))) if truthy(Some(v)) => Value::from(format!("{}1", to_str(Some(v)))),
                _ => Value::from(2),
            };
            let o = x.as_object_mut().unwrap();
            o.insert("count".into(), next);
            o.insert("last".into(), Value::from(e.now));
            return Recorded::Folded;
        }
        let mut o = Map::new();
        o.insert("at".into(), Value::from(e.now));
        o.insert("last".into(), Value::from(e.now));
        o.insert("count".into(), Value::from(1));
        o.insert("version".into(), Value::from(e.version));
        o.insert("source".into(), Value::from(jsjson::slice_utf16(e.source, 40)));
        o.insert("kind".into(), Value::from(jsjson::slice_utf16(e.kind, 30)));
        o.insert("message".into(), Value::from(msg));
        o.insert("stack".into(), Value::from(jsjson::slice_utf16(&clean(e.stack, &home), 2500)));
        o.insert("page".into(), Value::from(jsjson::slice_utf16(&clean(e.page, &home), 200)));
        items.push(Value::Object(o));
        if items.len() > MAX { let n = items.len() - MAX; items.drain(..n); }
        Recorded::Added
    }

    pub fn clear(&mut self) { self.list = Some(Vec::new()); }
    pub fn len(&mut self) -> usize { self.load().len() }
    /// JSON.stringify(list), what save() writes and what errors:show creates
    pub fn json(&mut self) -> String { jsjson::stringify(&Value::Array(self.load().clone())) }
    /// [...list].reverse() as JSON (errors:list)
    pub fn list_reversed(&mut self) -> String {
        let mut v = self.load().clone();
        v.reverse();
        jsjson::stringify(&Value::Array(v))
    }
    /// write tmp + rename; failures are swallowed like the JS
    pub fn flush(&mut self) {
        let text = self.json();
        let tmp = format!("{}.tmp", self.file.display());
        if fs::write(&tmp, text).is_ok() { let _ = fs::rename(&tmp, &self.file); }
    }

    fn shown(&mut self) -> Vec<Value> { self.load().iter().rev().take(60).cloned().collect() }

    /// at/last of the entries report() shows, flattened: the proxy formats them with the local time zone (JS Date) and passes them back
    pub fn report_times(&mut self) -> Vec<f64> {
        self.shown().iter().flat_map(|x| [num(x.get("at")), num(x.get("last"))]).collect()
    }

    /// `head`: the localized header lines (without the trailing empty one); `times`: formatted report_times; templates still hold their {names}.
    pub fn report(&mut self, head: &[String], times: &[String], tpl_times: &str, tpl_page: &str, none: &str) -> String {
        let items = self.shown();
        let mut parts: Vec<String> = Vec::new();
        for (i, x) in items.iter().enumerate() {
            let count = x.get("count");
            let mut first = format!("#{} {}", i + 1, times.get(i * 2).map(String::as_str).unwrap_or(""));
            if num(count) > 1.0 {
                first.push(' ');
                first.push_str(&fill(tpl_times, &[("count", to_str(count)), ("last", times.get(i * 2 + 1).cloned().unwrap_or_default())]));
            }
            first.push_str(&format!(" · {} · {} · v{}", to_str(x.get("source")), to_str(x.get("kind")), to_str(x.get("version"))));
            let mut lines = vec![first];
            let msg = x.get("message");
            if truthy(msg) { lines.push(to_str(msg)); }
            let page = x.get("page");
            if truthy(page) { lines.push(fill(tpl_page, &[("page", to_str(page))])); }
            if let Some(Value::String(st)) = x.get("stack") {
                if !st.is_empty() && Some(x.get("stack")) != Some(msg) {
                    lines.push(st.split('\n').take(8).collect::<Vec<_>>().join("\n"));
                }
            }
            parts.push(lines.into_iter().filter(|l| !l.is_empty()).collect::<Vec<_>>().join("\n"));
        }
        let body = parts.join("\n\n");
        let mut all: Vec<String> = head.to_vec();
        all.push(String::new());
        all.push(if body.is_empty() { none.to_string() } else { body });
        all.join("\n")
    }
}

fn num(v: Option<&Value>) -> f64 { v.and_then(|v| v.as_f64()).unwrap_or(f64::NAN) }
fn truthy(v: Option<&Value>) -> bool {
    match v { None | Some(Value::Null) => false, Some(Value::Bool(b)) => *b, Some(Value::Number(n)) => n.as_f64().map(|f| f != 0.0).unwrap_or(true), Some(Value::String(s)) => !s.is_empty(), _ => true }
}
/// String(x) for the value kinds a log file can hold
fn to_str(v: Option<&Value>) -> String {
    match v {
        None => "undefined".into(),
        Some(Value::Null) => "null".into(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Number(n)) => match n.as_f64() { Some(f) if f.is_nan() => "NaN".into(), Some(f) if f.is_infinite() => (if f > 0.0 { "Infinity" } else { "-Infinity" }).into(), Some(f) => jsjson::js_number(f), None => n.to_string() },
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(a)) => a.iter().map(|x| if x.is_null() { String::new() } else { to_str(Some(x)) }).collect::<Vec<_>>().join(","),
        Some(Value::Object(_)) => "[object Object]".into(),
    }
}
/// main-locale.cjs t(): replace /\{(\w+)\}/g with the value when given, keep the placeholder otherwise (single pass)
pub fn fill(tpl: &str, values: &[(&str, String)]) -> String {
    let c: Vec<char> = tpl.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < c.len() {
        if c[i] == '{' {
            let mut j = i + 1;
            while j < c.len() && is_word(c[j]) { j += 1; }
            if j > i + 1 && j < c.len() && c[j] == '}' {
                let name: String = c[i + 1..j].iter().collect();
                match values.iter().find(|(k, _)| *k == name) {
                    Some((_, v)) => out.push_str(v),
                    None => out.extend(&c[i..=j]),
                }
                i = j + 1;
                continue;
            }
        }
        out.push(c[i]);
        i += 1;
    }
    out
}
