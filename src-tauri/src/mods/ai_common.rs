//! Shared helpers of the stage-10 `ai` batch (agent_bridge, mcp_server, opencode_engine, grok_engine): JS value
//! semantics needed by the ported code (`JSON.stringify(v, null, n)`, `Number.prototype.toFixed`, `path.resolve`,
//! `s.slice(-n)`), child processes like Node's `execFile` / `spawn` (timeout, env edits, hidden window, `taskkill /T /F`),
//! `where.exe`, a streaming UTF-8 decoder (`stream.setEncoding('utf8')`), a cancel flag (AbortController) and the
//! line-start rule of a JS `m`-flag regex (`^` after `\n`, `\r`, U+2028, U+2029).
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// `JSON.stringify(v)` (`indent` None) or `JSON.stringify(v, null, n)`: numbers in JS form, strings as serde_json.
pub fn js_json(v: &Value, indent: Option<usize>) -> String {
    let mut out = String::new();
    write_js(v, indent, 0, &mut out);
    out
}
fn write_js(v: &Value, indent: Option<usize>, depth: usize, out: &mut String) {
    let nl = |out: &mut String, d: usize| {
        if let Some(n) = indent {
            out.push('\n');
            out.push_str(&" ".repeat(n * d));
        }
    };
    match v {
        Value::Number(n) => match n.as_i64() {
            Some(i) => out.push_str(&i.to_string()),
            None => {
                let f = n.as_f64().unwrap_or(f64::NAN);
                out.push_str(&if f.is_finite() { crate::jsutil::js_num(f) } else { "null".into() })
            }
        },
        Value::Array(a) => {
            if a.is_empty() {
                out.push_str("[]");
                return;
            }
            out.push('[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                nl(out, depth + 1);
                write_js(x, indent, depth + 1, out);
            }
            nl(out, depth);
            out.push(']');
        }
        Value::Object(o) => {
            if o.is_empty() {
                out.push_str("{}");
                return;
            }
            out.push('{');
            for (i, (k, x)) in o.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                nl(out, depth + 1);
                out.push_str(&serde_json::to_string(k).unwrap_or_default());
                out.push(':');
                if indent.is_some() {
                    out.push(' ');
                }
                write_js(x, indent, depth + 1, out);
            }
            nl(out, depth);
            out.push('}');
        }
        other => out.push_str(&other.to_string()),
    }
}

/// A value read back from the page / sidecar (codec tags) as `JSON.stringify` would see the structured-cloned value:
/// `undefined` -> None (dropped from objects, `null` in arrays), NaN/Infinity -> null, Date -> ISO string,
/// Map/Set/Error/typed arrays -> `{}`-like objects.
pub fn from_tagged(v: &Value) -> Option<Value> {
    match v {
        Value::Array(a) => Some(Value::Array(a.iter().map(|x| from_tagged(x).unwrap_or(Value::Null)).collect())),
        Value::Object(o) => {
            if o.len() == 1 {
                let (k, x) = o.iter().next().unwrap();
                match k.as_str() {
                    "$x" => return None,
                    "$n" => return Some(if x == "-0" { Value::from(0) } else { Value::Null }),
                    "$b" => return Some(x.clone()),
                    "$d" => {
                        let ms = x.as_f64().unwrap_or(f64::NAN);
                        return Some(iso(ms).map(Value::String).unwrap_or(Value::Null));
                    }
                    "$u" | "$a" | "$m" | "$s" | "$e" => return Some(Value::Object(Default::default())),
                    "$o" => {
                        let inner = x.as_object().cloned().unwrap_or_default();
                        return Some(Value::Object(inner.iter().filter_map(|(k, x)| from_tagged(x).map(|v| (k.clone(), v))).collect()));
                    }
                    _ => {}
                }
            }
            Some(Value::Object(o.iter().filter_map(|(k, x)| from_tagged(x).map(|v| (k.clone(), v))).collect()))
        }
        other => Some(other.clone()),
    }
}

/// `new Date(ms).toISOString()`
pub fn iso(ms: f64) -> Option<String> {
    if !ms.is_finite() {
        return None;
    }
    let ts = jiff::Timestamp::from_millisecond(ms as i64).ok()?;
    Some(ts.strftime("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
}
pub fn now_iso() -> String {
    let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as f64).unwrap_or(0.0);
    iso(ms).unwrap_or_default()
}

/// Value as it goes into an IPC result / event: `undefined` is the codec tag, everything else wrapped.
pub fn ipc_value(v: Option<Value>) -> Value {
    match v {
        None => crate::ipc::undef(),
        Some(v) => crate::ipc::wrap(v),
    }
}

/// `Number(x).toFixed(digits)` (ties round away from zero, like the spec's "pick the larger n" on |x|).
pub fn to_fixed(x: f64, digits: usize) -> String {
    if x.is_nan() {
        return "NaN".into();
    }
    if x.abs() >= 1e21 || x.is_infinite() {
        return crate::jsutil::js_num(x);
    }
    let neg = x < 0.0;
    let a = x.abs();
    // exact decimal expansion of the double (enough digits to see an exact tie)
    let s = format!("{a:.60}");
    let (ip, fp) = s.split_once('.').unwrap_or((&s, ""));
    let mut digs: Vec<u8> = ip.bytes().chain(fp.bytes().take(digits)).map(|b| b - b'0').collect();
    let rest = &fp[digits.min(fp.len())..];
    let round_up = rest.as_bytes().first().is_some_and(|d| *d >= b'5');
    if round_up {
        let mut i = digs.len();
        loop {
            if i == 0 {
                digs.insert(0, 1);
                break;
            }
            i -= 1;
            if digs[i] == 9 {
                digs[i] = 0;
            } else {
                digs[i] += 1;
                break;
            }
        }
    }
    let int_len = digs.len() - digits;
    let mut out = String::new();
    let all_zero = digs.iter().all(|d| *d == 0);
    if neg && !all_zero {
        out.push('-');
    }
    for (i, d) in digs.iter().enumerate() {
        if i == int_len && digits > 0 {
            out.push('.');
        }
        out.push((b'0' + d) as char);
    }
    if int_len == 0 {
        out.insert(if out.starts_with('-') { 1 } else { 0 }, '0');
    }
    out
}

/// `s.slice(-n)` in UTF-16 units (a surrogate pair cut in half is dropped).
pub fn tail16(s: &str, n: usize) -> String {
    let total = crate::jsutil::len16(s);
    if total <= n {
        return s.to_string();
    }
    let skip = total - n;
    let mut used = 0;
    for (i, c) in s.char_indices() {
        if used >= skip {
            return s[i..].to_string();
        }
        used += c.len_utf16();
    }
    String::new()
}

/// JS `m`-flag `^` positions (byte offsets): 0 and after every `\n`, `\r`, U+2028, U+2029.
pub fn line_starts(s: &str) -> Vec<usize> {
    let mut v = vec![0];
    for (i, c) in s.char_indices() {
        if matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}') {
            v.push(i + c.len_utf8());
        }
    }
    v
}
/// `\s*$` (JS `m` flag) at byte offset `at`: some position in the following whitespace run is a line end or the end.
pub fn ws_then_eol(s: &str, at: usize) -> bool {
    for c in s[at..].chars() {
        if matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}') {
            return true;
        }
        if !(c.is_whitespace() || c == '\u{feff}') {
            return false;
        }
    }
    true
}

/// `path.resolve(p)` on Windows: absolute, `/` -> `\`, `.`/`..` folded, no trailing separator (except a root).
pub fn resolve_path(p: &str) -> String {
    let p = p.replace('/', "\\");
    let abs = p.len() >= 2 && p.as_bytes()[1] == b':' || p.starts_with("\\\\");
    let full = if abs {
        p
    } else {
        let cwd = std::env::current_dir().map(|d| d.to_string_lossy().to_string()).unwrap_or_default();
        if p.starts_with('\\') {
            format!("{}{}", &cwd[..2.min(cwd.len())], p)
        } else {
            format!("{cwd}\\{p}")
        }
    };
    let (prefix, rest) = if full.starts_with("\\\\") {
        let parts: Vec<&str> = full[2..].splitn(3, '\\').collect();
        let pre = format!("\\\\{}\\{}", parts.first().unwrap_or(&""), parts.get(1).unwrap_or(&""));
        (pre, parts.get(2).map(|s| s.to_string()).unwrap_or_default())
    } else {
        match (full.get(..2), full.get(2..)) {
            (Some(a), Some(b)) => (a.to_string(), b.to_string()),
            _ => (String::new(), full.clone()), // the process folder could not be read: no drive in front
        }
    };
    let mut segs: Vec<&str> = vec![];
    for s in rest.split('\\') {
        match s {
            "" | "." => {}
            ".." => {
                segs.pop();
            }
            x => segs.push(x),
        }
    }
    format!("{prefix}\\{}", segs.join("\\"))
}

pub fn is_file(p: &Path) -> bool {
    std::fs::metadata(p).map(|m| m.is_file()).unwrap_or(false)
}
/// `os.homedir()` (USERPROFILE on Windows).
pub fn home() -> PathBuf {
    std::env::var_os("USERPROFILE").filter(|s| !s.is_empty()).map(PathBuf::from).unwrap_or_default()
}
/// `path.join(process.env[name]||'', ...)`: an unset variable gives a relative path, like the JS.
pub fn env_dir(name: &str) -> PathBuf {
    PathBuf::from(std::env::var(name).unwrap_or_default())
}

/// Environment of a child: start from this process's env (`{...process.env}`), remove, then set.
#[derive(Clone, Default)]
pub struct EnvSpec {
    pub remove: Vec<String>,
    pub set: Vec<(String, String)>,
}
impl EnvSpec {
    /// `cliEnv()`: process env without ELECTRON_RUN_AS_NODE.
    pub fn cli() -> EnvSpec {
        EnvSpec { remove: vec!["ELECTRON_RUN_AS_NODE".into()], set: vec![] }
    }
    pub fn with(mut self, k: &str, v: &str) -> EnvSpec {
        self.set.push((k.into(), v.into()));
        self
    }
    pub fn apply(&self, cmd: &mut tokio::process::Command) {
        for k in &self.remove {
            cmd.env_remove(k);
        }
        for (k, v) in &self.set {
            cmd.env(k, v);
        }
    }
}

pub fn command(file: &str, args: &[String], cwd: Option<&Path>, env: Option<&EnvSpec>) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(file);
    cmd.args(args);
    if let Some(d) = cwd {
        cmd.current_dir(d);
    }
    if let Some(e) = env {
        e.apply(&mut cmd);
    }
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW (windowsHide)
    cmd
}

pub struct RunOut {
    /// `e ? (e.code ?? 1) : 0`; a spawn failure or a timeout kill counts as 1.
    pub code: i64,
    pub out: String,
    pub err: String,
}

/// `execFile(file, args, {windowsHide:true, timeout, cwd, env}, cb)` resolved as agent-bridge's `run()`.
pub async fn run(file: &str, args: &[&str], timeout_ms: u64, cwd: Option<&Path>, env: Option<&EnvSpec>) -> RunOut {
    use tokio::io::AsyncReadExt as _;
    let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    let mut cmd = command(file, &args, cwd, env);
    cmd.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).kill_on_drop(true);
    let Ok(mut child) = cmd.spawn() else { return RunOut { code: 1, out: String::new(), err: String::new() } };
    let mut so = child.stdout.take().unwrap();
    let mut se = child.stderr.take().unwrap();
    let (mut ob, mut eb) = (Vec::new(), Vec::new());
    let work = async {
        let (_, _, st) = tokio::join!(so.read_to_end(&mut ob), se.read_to_end(&mut eb), child.wait());
        st
    };
    let st = if timeout_ms > 0 { tokio::time::timeout(Duration::from_millis(timeout_ms), work).await.ok() } else { Some(work.await) };
    let code = match st {
        Some(Ok(s)) => s.code().map(|c| c as u32 as i64).unwrap_or(1),
        _ => {
            if let Some(pid) = child.id() {
                kill_tree(pid);
            }
            let _ = child.kill().await;
            1
        }
    };
    RunOut { code, out: String::from_utf8_lossy(&ob).into_owned(), err: String::from_utf8_lossy(&eb).into_owned() }
}

/// `where.exe name` lines, trimmed, non-empty ([] on failure).
pub async fn where_exe(name: &str) -> Vec<String> {
    let r = run("where.exe", &[name], 0, None, None).await;
    if r.code != 0 {
        return vec![];
    }
    r.out.split('\n').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
}

/// `execFile('taskkill',['/PID',pid,'/T','/F'])`, fire and forget.
pub fn kill_tree(pid: u32) {
    let mut cmd = std::process::Command::new("taskkill");
    cmd.args(["/PID", &pid.to_string(), "/T", "/F"]).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        cmd.creation_flags(0x0800_0000);
    }
    if let Ok(mut c) = cmd.spawn() {
        std::thread::spawn(move || {
            let _ = c.wait();
        });
    }
}

/// `readable.setEncoding('utf8')`: bytes in, complete characters out (an invalid byte becomes U+FFFD).
#[derive(Default)]
pub struct Utf8Stream {
    pending: Vec<u8>,
}
impl Utf8Stream {
    pub fn push(&mut self, chunk: &[u8]) -> String {
        self.pending.extend_from_slice(chunk);
        let mut out = String::new();
        let mut buf = std::mem::take(&mut self.pending);
        loop {
            match std::str::from_utf8(&buf) {
                Ok(s) => {
                    out.push_str(s);
                    buf.clear();
                    break;
                }
                Err(e) => {
                    let good = e.valid_up_to();
                    out.push_str(std::str::from_utf8(&buf[..good]).unwrap());
                    match e.error_len() {
                        Some(n) => {
                            out.push('\u{fffd}');
                            buf.drain(..good + n);
                        }
                        None => {
                            buf.drain(..good);
                            self.pending = buf;
                            return out;
                        }
                    }
                }
            }
        }
        out
    }
}

/// AbortController: `cancel()` once; `cancelled()` resolves after it.
#[derive(Clone)]
pub struct Cancel {
    tx: std::sync::Arc<tokio::sync::watch::Sender<bool>>,
}
impl Default for Cancel {
    fn default() -> Self {
        Cancel { tx: std::sync::Arc::new(tokio::sync::watch::channel(false).0) }
    }
}
impl Cancel {
    pub fn cancel(&self) {
        self.tx.send_replace(true);
    }
    pub fn is_cancelled(&self) -> bool {
        *self.tx.borrow()
    }
    pub async fn cancelled(&self) {
        let mut rx = self.tx.subscribe();
        let _ = rx.wait_for(|v| *v).await;
    }
}

/// Contract-test mode: headless harness with `PENNY_S10_TEST=1` (fake page / windows, test-only URLs).
pub fn test_mode(ctx: &crate::ipc::Ctx) -> bool {
    ctx.app.is_none() && std::env::var("PENNY_S10_TEST").as_deref() == Ok("1")
}

/// JS truthiness of an optional value (None = undefined).
pub fn truthy(v: Option<&Value>) -> bool {
    v.is_some_and(|v| !super::ui_common::falsy(v))
}
/// `String(v)` with None = "undefined".
pub fn js_str(v: Option<&Value>) -> String {
    match v {
        None => "undefined".into(),
        Some(v) => crate::jsutil::js_string(v),
    }
}
