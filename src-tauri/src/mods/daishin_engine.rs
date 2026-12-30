//! Port of `daishin-engine.cjs`: 대신증권 CYBOS/CREON through the read-only 32-bit Python bridge
//! `brokers/daishin_bridge.py`, spawned the same way (`py -3-32 -u <script>`, or `<bridgePython> -u <script>` when the
//! user picked a python.exe; `PYTHONIOENCODING=utf-8`, no window) with tokio::process, JSON lines over stdin/stdout.
//! The bridge has no order operation; this engine only asks status / candles / accounts / flow / subscribe.
//!
//! Differences:
//! - stdout is split into lines like Node readline (`\n`, `\r\n`, `\r`); a line that is not JSON is ignored as in JS.
//!   A JSON line that is not an object is ignored too (the JS would throw inside the line handler).
//! - spawn failure (`child.on('error')`) is reported when the request is made (same message, same retry).
use super::broker_common::{self as bc, s, truthy, Clock, StreamFn};
use super::broker_engine::{bc_same, js_cmp, R};
use super::main_locale::l;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

/// `bridgePath(dir)`: `<app>/brokers/daishin_bridge.py` (outside app.asar)
pub fn bridge_path(root: &std::path::Path) -> PathBuf {
    let p = root.join("brokers").join("daishin_bridge.py");
    let t = p.to_string_lossy().to_string();
    let t = regex::Regex::new(r"app\.asar([\\/])").unwrap().replace(&t, "app.asar.unpacked$1").to_string();
    PathBuf::from(t)
}

struct Pending {
    tx: oneshot::Sender<R<Value>>,
    timer: JoinHandle<()>,
}
struct Child {
    id: u64,
    stdin: mpsc::UnboundedSender<Option<String>>,
    kill: Option<oneshot::Sender<()>>,
}
struct St {
    state: String,
    symbols: Vec<Value>,
    generation: u64,
    received_ticks: u64,
    child: Option<Child>,
    next_child: u64,
    sequence: u64,
    pending: HashMap<u64, Pending>,
    retry: Option<JoinHandle<()>>,
}

pub struct DaishinEngine {
    pub profile: Value,
    clock: Clock,
    script: PathBuf,
    st: Mutex<St>,
    listeners: Mutex<Vec<StreamFn>>,
    me: Weak<DaishinEngine>,
}

impl DaishinEngine {
    /// `new DaishinEngine({profile, clock})`; `root` = the app folder (bridge script location)
    pub fn new(profile: Value, clock: Option<Clock>, root: &std::path::Path) -> Arc<DaishinEngine> {
        Arc::new_cyclic(|me| DaishinEngine {
            profile,
            clock: clock.unwrap_or_else(bc::system_clock),
            script: bridge_path(root),
            st: Mutex::new(St { state: "idle".into(), symbols: vec![], generation: 0, received_ticks: 0, child: None, next_child: 0, sequence: 0, pending: HashMap::new(), retry: None }),
            listeners: Mutex::new(vec![]),
            me: me.clone(),
        })
    }
    pub fn now(&self) -> f64 {
        (self.clock)()
    }
    pub fn state(&self) -> String {
        self.st.lock().unwrap().state.clone()
    }
    pub fn symbols(&self) -> Vec<Value> {
        self.st.lock().unwrap().symbols.clone()
    }
    pub fn received_ticks(&self) -> u64 {
        self.st.lock().unwrap().received_ticks
    }
    pub fn on_stream(&self, f: StreamFn) {
        self.listeners.lock().unwrap().push(f);
    }
    fn emit(&self, payload: Value) {
        let ls: Vec<StreamFn> = self.listeners.lock().unwrap().clone();
        for f in ls {
            f(payload.clone());
        }
    }
    fn gen(&self) -> u64 {
        self.st.lock().unwrap().generation
    }

    /// `start()`: spawn the bridge once. Ok(None) = running; Ok(Some(id)) = spawn failed for child `id` (reported later).
    fn start(&self) -> R<Option<u64>> {
        let mut st = self.st.lock().unwrap();
        if st.child.is_some() {
            return Ok(None);
        }
        if !cfg!(windows) {
            return Err(l("ui.2b69b2679a63"));
        }
        let bp = self.profile.get("bridgePython").filter(|v| truthy(Some(v))).map(|v| s(Some(v)));
        let script = self.script.to_string_lossy().to_string();
        let (exe, args): (String, Vec<String>) = match &bp {
            Some(x) => (x.clone(), vec!["-u".into(), script]),
            None => ("py".into(), vec!["-3-32".into(), "-u".into(), script]),
        };
        st.next_child += 1;
        let id = st.next_child;
        let (tx, rx) = mpsc::unbounded_channel::<Option<String>>();
        let (ktx, krx) = oneshot::channel::<()>();
        st.child = Some(Child { id, stdin: tx, kill: Some(ktx) });
        drop(st);
        let mut cmd = tokio::process::Command::new(&exe);
        cmd.args(&args).env("PYTHONIOENCODING", "utf-8").stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).kill_on_drop(true);
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW (windowsHide)
        match cmd.spawn() {
            Err(_) => Ok(Some(id)),
            Ok(child) => {
                self.run_child(id, child, rx, krx);
                Ok(None)
            }
        }
    }
    fn run_child(&self, id: u64, mut child: tokio::process::Child, mut rx: mpsc::UnboundedReceiver<Option<String>>, krx: oneshot::Receiver<()>) {
        let mut stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let me = self.me.clone();
        // stdin writer
        tokio::spawn(async move {
            while let Some(m) = rx.recv().await {
                match m {
                    Some(line) => {
                        let ok = match stdin.as_mut() {
                            Some(w) => w.write_all(line.as_bytes()).await.is_ok() && w.flush().await.is_ok(),
                            None => false,
                        };
                        if !ok {
                            if let Some(e) = me.upgrade() {
                                e.fail(id, &l("ui.077fb18acac6"));
                            }
                            return;
                        }
                    }
                    None => {
                        stdin = None; // stdin.end()
                    }
                }
            }
        });
        if let Some(mut err) = stderr {
            tokio::spawn(async move {
                let mut b = [0u8; 4096];
                while matches!(err.read(&mut b).await, Ok(n) if n > 0) {}
            });
        }
        let me = self.me.clone();
        let reader = tokio::spawn(async move {
            let Some(mut out) = stdout else { return };
            let mut buf: Vec<u8> = vec![];
            let mut b = [0u8; 65536];
            loop {
                let n = match out.read(&mut b).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                buf.extend_from_slice(&b[..n]);
                // split at \n, \r\n or a lone \r (a \r at the end waits for the next chunk)
                loop {
                    let Some(i) = buf.iter().position(|c| *c == b'\n' || *c == b'\r') else { break };
                    if buf[i] == b'\r' && i + 1 == buf.len() {
                        break;
                    }
                    let line = String::from_utf8_lossy(&buf[..i]).into_owned();
                    let skip = if buf[i] == b'\r' && buf.get(i + 1) == Some(&b'\n') { 2 } else { 1 };
                    buf.drain(..i + skip);
                    if let Some(e) = me.upgrade() {
                        e.on_line(id, &line);
                    }
                }
            }
            if !buf.is_empty() {
                let line = String::from_utf8_lossy(&buf).into_owned();
                if let Some(e) = me.upgrade() {
                    e.on_line(id, &line);
                }
            }
        });
        let me = self.me.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = child.wait() => {}
                _ = krx => { let _ = child.start_kill(); let _ = child.wait().await; }
            }
            let _ = reader.await;
            if let Some(e) = me.upgrade() {
                e.fail(id, &l("ui.0a16b5cb0b1d"));
            }
        });
    }
    fn current(&self, id: u64) -> bool {
        self.st.lock().unwrap().child.as_ref().is_some_and(|c| c.id == id)
    }
    fn on_line(&self, id: u64, line: &str) {
        if !self.current(id) || crate::jsutil::len16(line) > 4 * 1024 * 1024 {
            return;
        }
        let Ok(r) = serde_json::from_str::<Value>(line) else { return };
        if !r.is_object() {
            return;
        }
        if r.get("event") == Some(&json!("trade")) {
            let t = r.get("data").cloned().unwrap_or(Value::Null);
            if t.is_null() || super::broker_flow::symbol_of(t.get("symbol")).is_err() {
                return;
            }
            let fin = |k: &str| t.get(k).and_then(Value::as_f64).filter(|x| x.is_finite());
            let symbols = self.symbols();
            let ok = t.get("symbol").is_some_and(|x| symbols.contains(x))
                && fin("price").is_some_and(|p| p > 0.0)
                && fin("volume").is_some_and(|v| v >= 0.0)
                && bc::parse_v(t.get("timestamp")).is_finite();
            if ok {
                self.st.lock().unwrap().received_ticks += 1;
                let topic = format!("trade:KR:{}", s(t.get("symbol")));
                self.emit(json!({"type": "message", "provider": "daishin", "topic": topic, "data": t}));
            }
            return;
        }
        let key = r.get("id").and_then(Value::as_f64).filter(|x| *x >= 0.0 && x.fract() == 0.0).map(|x| x as u64);
        let Some(key) = key else { return };
        let Some(p) = self.st.lock().unwrap().pending.remove(&key) else { return };
        p.timer.abort();
        let _ = p.tx.send(if truthy(r.get("ok")) {
            Ok(r.get("data").cloned().unwrap_or(Value::Null))
        } else {
            let e = if truthy(r.get("error")) { s(r.get("error")) } else { l("ui.97e1b8bf80d7") };
            Err(bc::slice16(&e, 240))
        });
    }
    /// `fail(child, error)`
    fn fail(&self, id: u64, error: &str) {
        let (pend, has_symbols) = {
            let mut st = self.st.lock().unwrap();
            if !st.child.as_ref().is_some_and(|c| c.id == id) {
                return;
            }
            st.child = None;
            let pend: Vec<Pending> = st.pending.drain().map(|x| x.1).collect();
            (pend, !st.symbols.is_empty())
        };
        for p in pend {
            p.timer.abort();
            let _ = p.tx.send(Err(error.to_string()));
        }
        if has_symbols {
            self.state_event("disconnected", error);
            self.set_retry();
        }
    }
    fn set_retry(&self) {
        let me = self.me.clone();
        let h = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(15000)).await;
            if let Some(e) = me.upgrade() {
                e.begin_connect();
            }
        });
        if let Some(old) = self.st.lock().unwrap().retry.replace(h) {
            old.abort();
        }
    }
    /// `request(op, params)`
    pub async fn request(&self, op: &str, params: &Value) -> R<Value> {
        let failed = self.start()?;
        let (tx, rx) = oneshot::channel();
        let id = {
            let mut st = self.st.lock().unwrap();
            st.sequence += 1;
            st.sequence
        };
        let me = self.me.clone();
        let timer = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(30000)).await;
            let Some(e) = me.upgrade() else { return };
            let p = e.st.lock().unwrap().pending.remove(&id);
            if let Some(p) = p {
                let _ = p.tx.send(Err(l("ui.6e0c1b0e3395")));
            }
            let cid = e.st.lock().unwrap().child.as_ref().map(|c| c.id);
            if let Some(cid) = cid {
                let kill = e.st.lock().unwrap().child.as_mut().and_then(|c| c.kill.take());
                e.fail(cid, &l("ui.a67ca137ed49"));
                if let Some(k) = kill {
                    let _ = k.send(());
                }
            }
        });
        let mut m = Map::new();
        m.insert("id".into(), json!(id));
        m.insert("op".into(), json!(op));
        if let Value::Object(p) = params {
            for (k, v) in p {
                m.insert(k.clone(), v.clone());
            }
        }
        {
            let mut st = self.st.lock().unwrap();
            st.pending.insert(id, Pending { tx, timer });
            if let Some(c) = &st.child {
                let _ = c.stdin.send(Some(format!("{}\n", bc::stringify(&Value::Object(m)))));
            }
        }
        if let Some(cid) = failed {
            self.fail(cid, &l("ui.4f7ca9a89499"));
        }
        rx.await.unwrap_or_else(|_| Err(l("ui.69abe76f5f1e")))
    }
    /// `accessToken()`
    pub async fn access_token(&self) -> R<String> {
        let r = self.request("status", &json!({})).await?;
        if !truthy(r.get("connected")) {
            return Err(l("ui.cd963e5b29e3"));
        }
        Ok("local-com-session".into())
    }
    /// `candles(req)`
    pub async fn candles(&self, req: &Value) -> R<Value> {
        super::broker_flow::symbol_of(req.get("symbol"))?;
        let iv = req.get("interval").and_then(Value::as_str);
        let bv = req.get("before").filter(|v| truthy(Some(v)));
        if !matches!(iv, Some("1m") | Some("1d")) || (bv.is_some() && !bc::parse_v(bv).is_finite()) {
            return Err(l("ui.39ba1ebf94e1"));
        }
        let r = self.request("candles", req).await?;
        Ok(bc::spread(&r, vec![("provider", json!("daishin"))]))
    }
    /// `accounts()`
    pub async fn accounts(&self) -> R<Value> {
        self.request("accounts", &json!({})).await
    }
    /// `flow(req)`
    pub async fn flow(&self, req: &Value) -> R<Value> {
        super::broker_flow::symbol_of(req.get("symbol"))?;
        let r = self.request("flow", req).await?;
        let latest = match r.get("rows") {
            Some(Value::Array(a)) => a.first().filter(|v| truthy(Some(v))).cloned().unwrap_or(Value::Null),
            Some(Value::String(t)) if !t.is_empty() => json!(t.chars().next().unwrap().to_string()),
            _ => Value::Null,
        };
        Ok(bc::spread(&r, vec![("provider", json!("daishin")), ("symbol", req.get("symbol").cloned().unwrap_or(Value::Null)), ("unit", json!("shares")), ("venue", json!("KRX")), ("receivedAt", json!(bc::iso(self.now())?)), ("latest", latest)]))
    }
    /// `stateEvent(state, error)` (no redaction: the bridge never sees a secret)
    pub fn state_event(&self, state: &str, error: &str) {
        self.st.lock().unwrap().state = state.to_string();
        self.emit(json!({"type": "state", "provider": "daishin", "state": state, "error": error}));
    }
    /// `subscribe(symbols)`
    pub fn subscribe(&self, symbols: &[Value]) {
        let mut next: Vec<Value> = vec![];
        for x in symbols.iter().map(|x| json!(s(Some(x)))) {
            if !next.iter().any(|y| bc_same(y, &x)) {
                next.push(x);
            }
        }
        next.retain(|x| bc::is_kr_code(x.as_str().unwrap_or("")));
        next.sort_by(|a, b| js_cmp(a.as_str().unwrap_or(""), b.as_str().unwrap_or("")));
        next.truncate(10);
        {
            let st = self.st.lock().unwrap();
            if next == st.symbols && ["connecting", "connected"].contains(&st.state.as_str()) {
                return;
            }
        }
        self.stop();
        let empty = next.is_empty();
        self.st.lock().unwrap().symbols = next;
        if empty {
            self.state_event("idle", "");
        } else {
            self.begin_connect();
        }
    }
    fn begin_connect(&self) {
        let g0 = self.gen();
        self.state_event("connecting", "");
        let Some(me) = self.me.upgrade() else { return };
        tokio::spawn(async move {
            let r: R<()> = async {
                me.access_token().await?;
                if g0 != me.gen() {
                    return Ok(());
                }
                let symbols = me.symbols();
                me.request("subscribe", &json!({"symbols": symbols})).await?;
                if g0 == me.gen() {
                    me.state_event("connected", "");
                }
                Ok(())
            }
            .await;
            if let Err(e) = r {
                if g0 != me.gen() {
                    return;
                }
                me.state_event("error", &e);
                me.set_retry();
            }
        });
    }
    /// `stop()`
    pub fn stop(&self) {
        let (child, pend) = {
            let mut st = self.st.lock().unwrap();
            st.generation += 1;
            if let Some(r) = st.retry.take() {
                r.abort();
            }
            let child = st.child.take();
            let pend: Vec<Pending> = st.pending.drain().map(|x| x.1).collect();
            st.state = "idle".into();
            (child, pend)
        };
        if let Some(mut c) = child {
            let _ = c.stdin.send(None);
            if let Some(k) = c.kill.take() {
                let _ = k.send(());
            }
        }
        for p in pend {
            p.timer.abort();
            let _ = p.tx.send(Err(l("ui.69abe76f5f1e")));
        }
    }
}

