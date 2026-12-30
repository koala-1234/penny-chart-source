//! Port of `crypto-socket.cjs` (+ the `socket-retire.cjs` rule: a retired socket's late events never reach the app):
//! channels `crypto:subscribe`, `crypto:unsubscribe`; event `crypto:event` to the subscribing window.
//! One exchange websocket per `symbol|interval`, shared by every subscriber; first connect 250 ms after the first
//! subscription; reconnect 1 s, doubling to 30 s (reset on open); ping every 30 s; at most 16 subscriptions per window.
//! Upbit: `wss://api.upbit.com/websocket/v1` + the ticket/candle/format message; Binance: `.../ws/<sym>@kline_<iv>`.
//!
//! Host wiring: `window_closed(win)` must be called when a window is destroyed (Electron's `sender.once('destroyed')`);
//! `shutdown()` on quit (`app.on('will-quit')`). The owner of a subscription is the window id (`Call::win`) instead of the
//! webContents id; both are unique per window.
//!
//! Tests: `PENNY_CRYPTO_WS_UPBIT` (whole URL) and `PENNY_CRYPTO_WS_BINANCE` (prefix that replaces
//! `wss://data-stream.binance.vision/ws/`) point the sockets at a local fake server. In the headless harness
//! (`ctx.app == None`) the channel `__test:hubfree:cryptoDestroyed` [win] calls `window_closed`.
//!
//! Differences: `ws` emits `error` then `close` for a failed connect or a protocol error and only `close` for a plain
//! drop; tungstenite's error kinds are mapped the same way (connect/protocol/UTF-8 errors = two `reconnecting` events,
//! IO reset / closed = one). The V8 JSON.parse error text is reproduced for the common shapes only
//! (`market_common::json_parse_error`).
use super::main_locale::t;
use crate::ipc::{Ctx, Router};
use futures_util::{SinkExt as _, StreamExt as _};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_tungstenite::tungstenite::{Error as WsError, Message};

const UPBIT: &str = "wss://api.upbit.com/websocket/v1";
const BINANCE: &str = "wss://data-stream.binance.vision/ws/";

struct Session {
    id: u64,
    /// insertion order = JS Map order of `s.listeners` (ref -> window)
    listeners: Vec<(String, u64)>,
    open: bool,
    task: Option<tokio::task::AbortHandle>,
}

#[derive(Default)]
struct State {
    sessions: HashMap<String, Session>,
    /// ref ("owner|id") -> session key, insertion order kept
    subscriptions: Vec<(String, String)>,
}

static ST: OnceLock<Mutex<State>> = OnceLock::new();
static CTX: OnceLock<Arc<Ctx>> = OnceLock::new();
static NEXT: AtomicU64 = AtomicU64::new(1);

fn st() -> std::sync::MutexGuard<'static, State> {
    ST.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner())
}

fn close_session(s: &mut State, key: &str) {
    if let Some(sess) = s.sessions.remove(key) {
        if let Some(t) = sess.task {
            // dropping the task drops the socket without a close frame, like ws.terminate()
            t.abort();
        }
    }
}

fn unsubscribe_ref(s: &mut State, r: &str) {
    let key = s.subscriptions.iter().position(|(k, _)| k == r).map(|i| s.subscriptions.remove(i).1);
    if let Some(key) = key {
        let empty = match s.sessions.get_mut(&key) {
            Some(sess) => {
                sess.listeners.retain(|(k, _)| k != r);
                sess.listeners.is_empty()
            }
            None => false,
        };
        if empty {
            close_session(s, &key);
        }
    }
}

/// Electron's `sender.once('destroyed')`: drop every subscription of that window. main.rs calls this on WindowEvent::Destroyed.
pub fn window_closed(win: u64) {
    let mut s = st();
    let prefix = format!("{win}|");
    let refs: Vec<String> = s.subscriptions.iter().filter(|(k, _)| k.starts_with(&prefix)).map(|(k, _)| k.clone()).collect();
    for r in refs {
        // JS: unsubscribe(owner, ref.split('|')[1])
        let id = r.split('|').nth(1).unwrap_or("");
        unsubscribe_ref(&mut s, &format!("{win}|{id}"));
    }
}

/// `app.on('will-quit')`: close every exchange socket.
#[allow(dead_code)] // called by main.rs once it is wired
pub fn shutdown() {
    let mut s = st();
    let keys: Vec<String> = s.sessions.keys().cloned().collect();
    for k in keys {
        close_session(&mut s, &k);
    }
}

/// `send(s, event)`: every listener of the session, `{subscriptionId, ...event}`. None when the session is gone.
fn send(key: &str, sid: u64, event: &[(&str, Value)]) -> bool {
    let targets: Vec<(String, u64)> = {
        let s = st();
        match s.sessions.get(key) {
            Some(sess) if sess.id == sid => sess.listeners.clone(),
            _ => return false,
        }
    };
    let Some(ctx) = CTX.get() else { return true };
    for (r, win) in targets {
        let mut m = Map::new();
        m.insert("subscriptionId".into(), Value::String(r.rsplit('|').next().unwrap_or("").to_string()));
        for (k, v) in event {
            m.insert((*k).into(), v.clone());
        }
        ctx.emit(win, "crypto:event", vec![Value::Object(m)]);
    }
    true
}

fn set_open(key: &str, sid: u64, open: bool) -> bool {
    let mut s = st();
    match s.sessions.get_mut(key) {
        Some(sess) if sess.id == sid => {
            sess.open = open;
            true
        }
        _ => false,
    }
}

fn url_of(symbol: &str, interval: &str) -> String {
    if symbol.starts_with("KRW-") {
        return std::env::var("PENNY_CRYPTO_WS_UPBIT").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| UPBIT.into());
    }
    let base = std::env::var("PENNY_CRYPTO_WS_BINANCE").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| BINANCE.into());
    let iv = match interval {
        "1W" => "1w",
        "1mo" => "1M",
        x => x,
    };
    format!("{base}{}@kline_{iv}", symbol.to_lowercase())
}

trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}
type Ws = tokio_tungstenite::WebSocketStream<Box<dyn Io>>;

fn tls() -> Arc<rustls::ClientConfig> {
    static C: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    C.get_or_init(|| {
        #[allow(deprecated)] // same ring provider owner_link / reqwest use here
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let cfg = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("tls versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
        Arc::new(cfg)
    })
    .clone()
}

async fn connect(url: &str) -> Result<Ws, String> {
    let u = url::Url::parse(url).map_err(|e| e.to_string())?;
    let host = u.host_str().ok_or("no host")?.to_string();
    let secure = u.scheme() == "wss";
    let port = u.port().unwrap_or(if secure { 443 } else { 80 });
    let tcp = tokio::net::TcpStream::connect((host.as_str(), port)).await.map_err(|e| e.to_string())?;
    let _ = tcp.set_nodelay(true);
    let io: Box<dyn Io> = if secure {
        let name = rustls::pki_types::ServerName::try_from(host.clone()).map_err(|e| e.to_string())?;
        Box::new(tokio_rustls::TlsConnector::from(tls()).connect(name, tcp).await.map_err(|e| e.to_string())?)
    } else {
        Box::new(tcp)
    };
    let (ws, _) = tokio_tungstenite::client_async(url, io).await.map_err(|e| e.to_string())?;
    Ok(ws)
}

fn now_ms() -> u128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0)
}

/// `s.ws.on('message')`: JSON, `{error}` -> state error, else `{type:'message', data}`.
fn on_message(key: &str, sid: u64, raw: &[u8]) {
    let text = String::from_utf8_lossy(raw);
    let r: Result<Value, String> = match serde_json::from_str::<Value>(&text) {
        Err(_) => Err(super::market_common::json_parse_error(&text)),
        Ok(Value::Null) => Err("Cannot read properties of null (reading 'error')".into()),
        Ok(data) => {
            let e = data.get("error").filter(|e| super::market_common::truthy(e));
            match e {
                Some(e) => Err(match e.get("message") {
                    // Error(undefined).message is ''; Error(null).message is 'null'
                    None => String::new(),
                    Some(m) => crate::jsutil::js_string(m),
                }),
                None => Ok(data),
            }
        }
    };
    match r {
        Ok(data) => send(key, sid, &[("type", json!("message")), ("data", crate::ipc::wrap(data))]),
        Err(m) => send(key, sid, &[("type", json!("state")), ("state", json!("error")), ("message", json!(m))]),
    };
}

/// One session's socket life: connect after 250 ms, reconnect with backoff until the task is aborted.
async fn run(key: String, sid: u64, symbol: String, interval: String) {
    tokio::time::sleep(Duration::from_millis(250)).await;
    let upbit = symbol.starts_with("KRW-");
    let mut delay: u64 = 1000;
    let reconnecting = [("type", json!("state")), ("state", json!("reconnecting"))];
    loop {
        match connect(&url_of(&symbol, &interval)).await {
            Err(_) => {
                // ws: 'error' then 'close'
                if !send(&key, sid, &reconnecting) {
                    return;
                }
                send(&key, sid, &reconnecting);
            }
            Ok(mut ws) => {
                delay = 1000;
                if !set_open(&key, sid, true) {
                    return;
                }
                send(&key, sid, &[("type", json!("state")), ("state", json!("connected"))]);
                if upbit {
                    let iv = match interval.as_str() {
                        "1h" => "60m",
                        "4h" => "240m",
                        x => x,
                    };
                    let msg = json!([{"ticket": format!("openalgo-{}", now_ms())}, {"type": format!("candle.{iv}"), "codes": [symbol]}, {"format": "DEFAULT"}]);
                    let _ = ws.send(Message::text(msg.to_string())).await;
                }
                let mut ping = tokio::time::interval_at(tokio::time::Instant::now() + Duration::from_secs(30), Duration::from_secs(30));
                let mut errored = false;
                loop {
                    tokio::select! {
                        m = ws.next() => match m {
                            Some(Ok(Message::Text(t))) => on_message(&key, sid, t.as_bytes()),
                            Some(Ok(Message::Binary(b))) => on_message(&key, sid, &b),
                            Some(Ok(_)) => {}
                            Some(Err(e)) => {
                                errored = !matches!(e, WsError::ConnectionClosed | WsError::AlreadyClosed | WsError::Io(_));
                                break;
                            }
                            None => break,
                        },
                        _ = ping.tick() => { let _ = ws.send(Message::Ping(Default::default())).await; }
                    }
                }
                drop(ws);
                if !set_open(&key, sid, false) {
                    return;
                }
                if errored {
                    send(&key, sid, &reconnecting);
                }
                send(&key, sid, &reconnecting);
            }
        }
        tokio::time::sleep(Duration::from_millis(delay)).await;
        delay = (delay * 2).min(30000);
    }
}

/// V8's TypeError for destructuring `{subscriptionId,...}` out of a missing argument.
fn destructure(c: &crate::ipc::Call) -> Result<Value, Value> {
    match c.args.first() {
        None => Err(crate::ipc::err("Cannot destructure property 'subscriptionId' of 'undefined' as it is undefined.")),
        Some(v) if crate::ipc::is_undef(v) => Err(crate::ipc::err("Cannot destructure property 'subscriptionId' of 'undefined' as it is undefined.")),
        Some(Value::Null) => Err(crate::ipc::err("Cannot destructure property 'subscriptionId' of 'object null' as it is null.")),
        Some(v) => Ok(crate::ipc::unwrap(v.clone())),
    }
}
/// `String(x)` where a missing property is `undefined`
fn js_str_prop(p: &Value, k: &str) -> String {
    match p.get(k) {
        None => "undefined".into(),
        Some(v) => crate::jsutil::js_string(v),
    }
}

fn subscribe(win: u64, p: &Value) -> Result<(), String> {
    let symbol = js_str_prop(p, "symbol");
    let interval = p.get("interval").and_then(|v| v.as_str()).unwrap_or("\u{0}").to_string();
    penny_core::crypto_backend::validate(&symbol, &interval).map_err(super::crypto_backend::fix)?;
    let id = js_str_prop(p, "subscriptionId");
    let n = crate::jsutil::len16(&id);
    if !(16..=64).contains(&n) || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return Err(t("en103.main.cryptoSock.id", &[]));
    }
    let r = format!("{win}|{id}");
    let mut s = st();
    unsubscribe_ref(&mut s, &r);
    let prefix = format!("{win}|");
    if s.subscriptions.iter().filter(|(k, _)| k.starts_with(&prefix)).count() >= 16 {
        return Err(t("en103.main.cryptoSock.max", &[]));
    }
    let key = format!("{symbol}|{interval}");
    if !s.sessions.contains_key(&key) {
        let sid = NEXT.fetch_add(1, Ordering::SeqCst);
        let task = tokio::spawn(run(key.clone(), sid, symbol.clone(), interval.clone())).abort_handle();
        s.sessions.insert(key.clone(), Session { id: sid, listeners: Vec::new(), open: false, task: Some(task) });
    }
    let sess = s.sessions.get_mut(&key).expect("session");
    sess.listeners.push((r.clone(), win));
    let open = sess.open;
    s.subscriptions.push((r, key));
    drop(s);
    if open {
        if let Some(ctx) = CTX.get() {
            let sub_id = p.get("subscriptionId").cloned().unwrap_or(Value::Null);
            ctx.emit(win, "crypto:event", vec![json!({"subscriptionId": sub_id, "type": "state", "state": "connected"})]);
        }
    }
    Ok(())
}

pub fn register(r: &mut Router, ctx: &Arc<Ctx>) {
    let _ = CTX.set(ctx.clone());
    r.handle("crypto:subscribe", |c| async move {
        let p = destructure(&c)?;
        Ok(match subscribe(c.win, &p) {
            Ok(()) => json!({"ok": true}),
            Err(m) => json!({"ok": false, "error": {"message": m}}),
        })
    });
    r.handle("crypto:unsubscribe", |c| async move {
        let p = destructure(&c)?;
        let id = js_str_prop(&p, "subscriptionId");
        unsubscribe_ref(&mut st(), &format!("{}|{id}", c.win));
        Ok(json!({"ok": true}))
    });
    if ctx.app.is_none() {
        r.handle("__test:hubfree:cryptoDestroyed", |c| async move {
            window_closed(c.arg(0).as_u64().unwrap_or(c.win));
            Ok(json!({"ok": true}))
        });
    }
}
