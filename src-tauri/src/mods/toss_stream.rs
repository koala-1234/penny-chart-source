//! Port of the realtime half of `toss-backend.cjs`: the Toss websocket (`wss://openapi-ws.tossinvest.com/ws/v1`, Bearer token,
//! subscription message `[{id}, {type:'trade:kr'|'trade:us', codes}, {type:'personal:order', codes}]`, `PING` every 60 s,
//! reconnect 1 s doubling to 30 s), the mock stream (trade + orderbook of every symbol every 500 ms), the per-window
//! subscriptions (`stream:subscribe` keeps at most 10 symbols over all windows, chart symbols first) and the
//! `stream:event` events to every stream window. Follows crypto_socket.rs (tokio-tungstenite over tokio-rustls; a retired
//! socket's late events never reach the app: every callback checks the connection generation, as socket-retire.cjs did).
//!
//! Stream windows: JS attached the main window in registerToss and the lab windows with `attachTossWindow`. Here
//! `attach_window(win)` does that (main.rs: main window + backtest/strategy lab windows); a window that calls
//! `stream:subscribe` is attached as well. `window_closed(win)` = the window's `'closed'` event.
//! `set_throttle_impl` = `webContents.setBackgroundThrottling(on)` of one window (host wiring).
//!
//! Test-only: `PENNY_TOSS_WS_URL` replaces the websocket URL (local fake server).
//! Differences: ws error texts: a refused handshake is "Unexpected server response: <status>" as in `ws`, other
//! tungstenite errors use their own text; close code without a close frame = 1006 as in `ws`.
#![allow(dead_code)]
use super::toss_api as api;
use crate::ipc::Ctx;
use futures_util::{SinkExt as _, StreamExt as _};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio_tungstenite::tungstenite::{client::IntoClientRequest as _, Message};

pub struct Realtime {
    pub symbols: Vec<String>,
    pub account_seq: String,
    pub state: String,
    pub retry: u32,
    pub last_error: Value,
    pub received_ticks: u64,
    generation: u64,
    ws: Option<tokio::task::AbortHandle>,
    ws_tx: Option<tokio::sync::mpsc::UnboundedSender<String>>,
    ws_open: bool,
    mock: Option<tokio::task::AbortHandle>,
    reconnect: Option<tokio::task::AbortHandle>,
}

#[derive(Default)]
struct Windows {
    /// insertion order (JS Set)
    stream: Vec<u64>,
    /// JS Map webContents.id -> {all, charts}
    subs: Vec<(u64, Vec<String>, Vec<String>)>,
}

static RT: Mutex<Option<Realtime>> = Mutex::new(None);
static WINS: Mutex<Option<Windows>> = Mutex::new(None);
static CTX: OnceLock<Arc<Ctx>> = OnceLock::new();
type ThrottleFn = Arc<dyn Fn(u64, bool) + Send + Sync>;
static THROTTLE: OnceLock<ThrottleFn> = OnceLock::new();
static LAST_CLEANUP: OnceLock<Arc<dyn Fn() + Send + Sync>> = OnceLock::new();
static KEEP_ALIVE: OnceLock<Arc<dyn Fn() -> bool + Send + Sync>> = OnceLock::new();

fn with<R>(f: impl FnOnce(&mut Realtime) -> R) -> R {
    let mut g = RT.lock().unwrap();
    let r = g.get_or_insert_with(|| Realtime { symbols: vec![], account_seq: String::new(), state: "disconnected".into(), retry: 0, last_error: Value::Null, received_ticks: 0, generation: 0, ws: None, ws_tx: None, ws_open: false, mock: None, reconnect: None });
    f(r)
}
fn wins<R>(f: impl FnOnce(&mut Windows) -> R) -> R {
    let mut g = WINS.lock().unwrap();
    f(g.get_or_insert_with(Windows::default))
}

pub fn init(ctx: &Arc<Ctx>) {
    let _ = CTX.set(ctx.clone());
}
/// Host wiring: what `webContents.setBackgroundThrottling(on)` does for window `win`.
pub fn set_throttle_impl(f: ThrottleFn) {
    let _ = THROTTLE.set(f);
}
/// toss_backend: `lastWindowCleanup` (called when the last stream window closes)
pub fn set_last_cleanup(f: Arc<dyn Fn() + Send + Sync>) {
    let _ = LAST_CLEANUP.set(f);
}
/// `app.openalgoBackground?.keepAlive()` (host wiring; false when not set)
pub fn set_keep_alive(f: Arc<dyn Fn() -> bool + Send + Sync>) {
    let _ = KEEP_ALIVE.set(f);
}
fn keep_alive() -> bool {
    KEEP_ALIVE.get().is_some_and(|f| f())
}
fn throttle(win: u64, on: bool) {
    if let Some(f) = THROTTLE.get() {
        f(win, on);
    }
}
/// `setBackgroundThrottling(!smooth && !keepAlive)` for every stream window (writeSettings with smoothRendering)
pub fn apply_throttling(off_smooth: bool) {
    let on = off_smooth && !keep_alive();
    for w in stream_windows() {
        throttle(w, on);
    }
}

/// `attachTossWindow(window)`
pub fn attach_window(win: u64) {
    let added = wins(|w| {
        if w.stream.contains(&win) {
            false
        } else {
            w.stream.push(win);
            true
        }
    });
    if added {
        throttle(win, !api::truthy(api::raw_settings().get("smoothRendering")) && !keep_alive());
    }
}
pub fn stream_windows() -> Vec<u64> {
    wins(|w| w.stream.clone())
}
/// `mainWindow` (first stream window)
pub fn main_window() -> Option<u64> {
    wins(|w| w.stream.first().copied())
}
/// The window's `'closed'` event.
pub fn window_closed(win: u64) {
    let (was, empty) = wins(|w| {
        let was = w.stream.contains(&win);
        w.stream.retain(|x| *x != win);
        w.subs.retain(|s| s.0 != win);
        (was, w.stream.is_empty())
    });
    if !was {
        return;
    }
    if empty {
        if let Some(f) = LAST_CLEANUP.get() {
            f();
        }
    } else {
        update_window_subscriptions();
    }
}

/// `sendStream(payload)`
pub fn send_stream(payload: Value) {
    let Some(ctx) = CTX.get() else { return };
    let p = crate::ipc::wrap(payload);
    for w in stream_windows() {
        ctx.emit(w, "stream:event", vec![p.clone()]);
    }
}
/// `webContents.send(ch, payload)` to every stream window (market:minute-filled)
pub fn send_windows(ch: &str, payload: Value) {
    let Some(ctx) = CTX.get() else { return };
    for w in stream_windows() {
        ctx.emit(w, ch, vec![crate::ipc::wrap(payload.clone())]);
    }
}

pub fn state_value() -> Value {
    with(|r| json!({"state": r.state, "receivedTicks": r.received_ticks, "lastError": r.last_error}))
}
pub fn state() -> String {
    with(|r| r.state.clone())
}
pub fn symbols() -> Vec<String> {
    with(|r| r.symbols.clone())
}

fn stop_mock(r: &mut Realtime) {
    if let Some(t) = r.mock.take() {
        t.abort();
    }
}
/// `cleanupRealtime(keepRetry)`
pub fn cleanup(keep_retry: bool) {
    with(|r| cleanup_locked(r, keep_retry));
}
fn cleanup_locked(r: &mut Realtime, keep_retry: bool) {
    r.generation += 1;
    if let Some(t) = r.reconnect.take() {
        t.abort();
    }
    stop_mock(r);
    if let Some(t) = r.ws.take() {
        // retireSocket: terminate without a close frame; late events are ignored by the generation check
        t.abort();
    }
    r.ws_tx = None;
    r.ws_open = false;
    if !keep_retry {
        r.retry = 0;
    }
}

fn mock_emit() {
    let syms = symbols();
    for symbol in syms {
        let snap = api::mock_snapshot(&symbol);
        let p = api::to_num(snap["prices"][0].get("lastPrice"));
        let ps = crate::jsutil::js_num(p);
        let n = api::now();
        let vol = 1 + api::hash_symbol(&format!("{symbol}{}", crate::jsutil::js_num(n))) % 300;
        let cur = if api::is_kr_symbol(&symbol) { "KRW" } else { "USD" };
        send_stream(json!({"type": "message", "topic": format!("trade:{}:{symbol}", api::market_of(&symbol)), "data": {"symbol": symbol, "price": ps, "lastPrice": ps, "volume": vol.to_string(), "timestamp": super::hub_common::iso(n), "currency": cur}}));
        let mut data = serde_json::Map::new();
        data.insert("symbol".into(), json!(symbol));
        if let Value::Object(o) = &snap["orderbook"] {
            for (k, v) in o {
                data.insert(k.clone(), v.clone());
            }
        }
        send_stream(json!({"type": "message", "topic": format!("orderbook:{}:{symbol}", api::market_of(&symbol)), "data": data}));
    }
}
fn start_mock() {
    with(|r| {
        stop_mock(r);
        r.state = "mock".into();
    });
    send_stream(json!({"type": "state", "state": "mock"}));
    mock_emit();
    let task = tokio::spawn(async {
        let mut iv = tokio::time::interval_at(tokio::time::Instant::now() + Duration::from_millis(500), Duration::from_millis(500));
        loop {
            iv.tick().await;
            mock_emit();
        }
    })
    .abort_handle();
    with(|r| r.mock = Some(task));
}

fn base36(mut n: u64) -> String {
    if n == 0 {
        return "0".into();
    }
    let d = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut s = vec![];
    while n > 0 {
        s.push(d[(n % 36) as usize]);
        n /= 36;
    }
    s.reverse();
    String::from_utf8(s).unwrap()
}
/// `subscriptionPayload()`
pub fn subscription_payload() -> Value {
    let (syms, acct) = with(|r| (r.symbols.clone(), r.account_seq.clone()));
    let kr: Vec<&String> = syms.iter().filter(|s| api::is_kr_symbol(s)).collect();
    let us: Vec<&String> = syms.iter().filter(|s| !api::is_kr_symbol(s)).collect();
    let mut arr = vec![json!({"id": format!("td-{}", base36(api::now().max(0.0) as u64))})];
    if !kr.is_empty() {
        arr.push(json!({"type": "trade:kr", "codes": kr}));
    }
    if !us.is_empty() {
        arr.push(json!({"type": "trade:us", "codes": us}));
    }
    if !acct.is_empty() {
        arr.push(json!({"type": "personal:order", "codes": [acct]}));
    }
    Value::Array(arr)
}
fn send_subscriptions() {
    let tx = with(|r| if r.ws_open { r.ws_tx.clone() } else { None });
    if let Some(tx) = tx {
        let _ = tx.send(subscription_payload().to_string());
    }
}

/// `updateWindowSubscriptions()`
pub fn update_window_subscriptions() {
    let mut next: Vec<String> = vec![];
    wins(|w| {
        for s in w.subs.iter().flat_map(|s| s.2.iter()).chain(w.subs.iter().flat_map(|s| s.1.iter())) {
            if !next.contains(s) {
                next.push(s.clone());
            }
        }
    });
    next.truncate(10);
    next.sort();
    let same = with(|r| next == r.symbols && ["connected", "connecting", "mock", "idle"].contains(&r.state.as_str()));
    if same {
        return;
    }
    let (open, empty) = with(|r| {
        r.symbols = next.clone();
        r.account_seq.clear();
        (r.ws_open, next.is_empty())
    });
    if empty {
        with(|r| {
            cleanup_locked(r, false);
            r.state = "idle".into();
        });
    } else if open && !api::mock_mode() {
        send_subscriptions();
    } else {
        connect();
    }
}

/// `stream:subscribe` after validation: the window's lists.
pub fn set_window_subscription(win: u64, all: Vec<String>, charts: Vec<String>) {
    attach_window(win);
    wins(|w| match w.subs.iter_mut().find(|s| s.0 == win) {
        Some(s) => {
            s.1 = all;
            s.2 = charts;
        }
        None => w.subs.push((win, all, charts)),
    });
    update_window_subscriptions();
}

fn retry_delay() -> u64 {
    with(|r| {
        let d = 30000u64.min(1000 * 2u64.pow(r.retry.min(5)));
        r.retry += 1;
        d
    })
}
fn schedule_reconnect(gen: u64) {
    let delay = retry_delay();
    let t = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(delay)).await;
        if with(|r| r.generation == gen) {
            connect();
        }
    })
    .abort_handle();
    with(|r| {
        if r.generation == gen {
            r.reconnect = Some(t);
        }
    });
}

/// 4.0.11: another device holds the Toss token (`toss_api::note_unauthorized`): stop the socket and the reconnect loop
/// without asking for a new token, until the user takes it back (`stream:reclaim`).
pub fn yield_to_other_device() {
    with(|r| {
        cleanup_locked(r, false);
        r.state = "yielded".into();
        r.last_error = Value::Null;
    });
    send_stream(json!({"type": "state", "state": "yielded"}));
}

/// `connectRealtime()`: the synchronous part runs now (mock stream starts before the caller returns), the token and the
/// socket in a task.
pub fn connect() {
    let gen = with(|r| {
        cleanup_locked(r, true);
        r.generation
    });
    if api::mock_mode() {
        start_mock();
        return;
    }
    let idle = with(|r| {
        if r.symbols.is_empty() && r.account_seq.is_empty() {
            r.state = "idle".into();
            true
        } else {
            false
        }
    });
    if idle {
        send_stream(json!({"type": "state", "state": "idle"}));
        return;
    }
    if api::yielded_at() > 0.0 {
        with(|r| r.state = "yielded".into());
        send_stream(json!({"type": "state", "state": "yielded"}));
        return;
    }
    tokio::spawn(async move {
        let token = match api::get_token(None).await {
            Ok(t) => t,
            Err(e) => {
                if !with(|r| r.generation == gen) {
                    return;
                }
                with(|r| {
                    r.state = "error".into();
                    r.last_error = json!(e.message);
                });
                send_stream(json!({"type": "state", "state": "error", "error": e.message}));
                if with(|r| !r.symbols.is_empty() || !r.account_seq.is_empty()) {
                    schedule_reconnect(gen);
                }
                return;
            }
        };
        if !with(|r| r.generation == gen) {
            return;
        }
        with(|r| r.state = "connecting".into());
        send_stream(json!({"type": "state", "state": "connecting"}));
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let task = tokio::spawn(run_socket(gen, token, rx)).abort_handle();
        with(|r| {
            if r.generation == gen {
                r.ws = Some(task);
                r.ws_tx = Some(tx);
            } else {
                task.abort();
            }
        });
    });
}

fn current(gen: u64) -> bool {
    with(|r| r.generation == gen)
}

fn ws_url() -> String {
    std::env::var("PENNY_TOSS_WS_URL").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| api::WS_URL.into())
}

trait Io: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send {}
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send> Io for T {}

fn tls() -> Arc<rustls::ClientConfig> {
    static C: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    C.get_or_init(|| {
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        Arc::new(rustls::ClientConfig::builder_with_provider(provider).with_safe_default_protocol_versions().expect("tls").with_root_certificates(roots).with_no_client_auth())
    })
    .clone()
}

async fn open(url: &str, token: &str) -> Result<tokio_tungstenite::WebSocketStream<Box<dyn Io>>, String> {
    let u = url::Url::parse(url).map_err(|e| e.to_string())?;
    let host = u.host_str().ok_or("Invalid URL")?.to_string();
    let secure = u.scheme() == "wss";
    let port = u.port().unwrap_or(if secure { 443 } else { 80 });
    let tcp = tokio::net::TcpStream::connect((host.as_str(), port)).await.map_err(|e| match e.kind() {
        std::io::ErrorKind::ConnectionRefused => format!("connect ECONNREFUSED {host}:{port}"),
        _ => e.to_string(),
    })?;
    let _ = tcp.set_nodelay(true);
    let io: Box<dyn Io> = if secure {
        let name = rustls::pki_types::ServerName::try_from(host.clone()).map_err(|e| e.to_string())?;
        Box::new(tokio_rustls::TlsConnector::from(tls()).connect(name, tcp).await.map_err(|e| e.to_string())?)
    } else {
        Box::new(tcp)
    };
    let mut req = url.into_client_request().map_err(|e| e.to_string())?;
    req.headers_mut().insert("Authorization", format!("Bearer {token}").parse().map_err(|_| "Invalid header".to_string())?);
    match tokio_tungstenite::client_async(req, io).await {
        Ok((ws, _)) => Ok(ws),
        Err(tokio_tungstenite::tungstenite::Error::Http(resp)) => Err(format!("Unexpected server response: {}", resp.status().as_u16())),
        Err(e) => Err(e.to_string()),
    }
}

fn on_error(gen: u64, msg: &str) {
    if !current(gen) {
        return;
    }
    if msg.contains("401") && api::note_unauthorized(None) {
        return; // another device took the token: yield_to_other_device has stopped the socket and told the windows
    }
    with(|r| r.last_error = json!(msg));
    send_stream(json!({"type": "state", "state": "error", "error": msg}));
}
fn on_close(gen: u64, code: u16, reason: String) {
    if !current(gen) {
        return;
    }
    with(|r| {
        r.state = "disconnected".into();
        r.ws_open = false;
        r.ws_tx = None;
    });
    send_stream(json!({"type": "state", "state": "disconnected", "code": code, "reason": reason}));
    if with(|r| !r.symbols.is_empty() || !r.account_seq.is_empty()) {
        schedule_reconnect(gen);
    }
}

async fn run_socket(gen: u64, token: String, mut rx: tokio::sync::mpsc::UnboundedReceiver<String>) {
    let ws = match tokio::time::timeout(Duration::from_millis(10000), open(&ws_url(), &token)).await {
        Ok(Ok(ws)) => ws,
        Ok(Err(m)) => {
            on_error(gen, &m);
            on_close(gen, 1006, String::new());
            return;
        }
        Err(_) => {
            on_error(gen, "Opening handshake has timed out");
            on_close(gen, 1006, String::new());
            return;
        }
    };
    if !current(gen) {
        return;
    }
    let (mut sink, mut stream) = ws.split();
    with(|r| {
        r.state = "connected".into();
        r.retry = 0;
        r.last_error = Value::Null;
        r.ws_open = true;
    });
    send_stream(json!({"type": "state", "state": "connected"}));
    send_subscriptions();
    let mut ping = tokio::time::interval_at(tokio::time::Instant::now() + Duration::from_secs(60), Duration::from_secs(60));
    let (mut code, mut reason) = (1006u16, String::new());
    loop {
        tokio::select! {
            m = stream.next() => match m {
                Some(Ok(Message::Text(t))) => on_message(gen, t.as_str()),
                Some(Ok(Message::Binary(b))) => on_message(gen, &String::from_utf8_lossy(&b)),
                Some(Ok(Message::Close(f))) => {
                    if let Some(f) = f { code = f.code.into(); reason = f.reason.to_string(); } else { code = 1005; }
                }
                Some(Ok(_)) => {}
                Some(Err(e)) => {
                    use tokio_tungstenite::tungstenite::Error as E;
                    if !matches!(e, E::ConnectionClosed | E::AlreadyClosed | E::Io(_)) { on_error(gen, &e.to_string()); }
                    break;
                }
                None => break,
            },
            out = rx.recv() => match out {
                Some(text) => { let _ = sink.send(Message::text(text)).await; }
                None => {}
            },
            _ = ping.tick() => { let _ = sink.send(Message::text("PING")).await; }
        }
    }
    on_close(gen, code, reason);
}

fn on_message(gen: u64, text: &str) {
    if !current(gen) || text == "PONG" {
        return;
    }
    let payload = serde_json::from_str::<Value>(text).map(api::js_norm).unwrap_or_else(|_| json!({"type": "raw", "raw": text}));
    if payload.get("type").and_then(|v| v.as_str()) == Some("message") && payload.get("topic").and_then(|v| v.as_str()).is_some_and(|t| t.starts_with("trade:")) {
        with(|r| r.received_ticks += 1);
    }
    send_stream(payload);
}
