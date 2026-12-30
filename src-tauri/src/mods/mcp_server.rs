//! Port of `mcp-server.cjs`: the Penny Chart MCP server (stdio, newline-delimited JSON-RPC 2.0) that Claude Code /
//! Codex / OpenCode launch. It forwards tool calls to the running app over the token-protected 127.0.0.1 relay that
//! agent_bridge writes into `agent-bridge.json` (`OPENALGO_BRIDGE_FILE`).
//! Electron launched the copied script with `ELECTRON_RUN_AS_NODE=1`; here it is the subcommand
//! `penny-chart-rust.exe --mcp-server` (no Node): main.rs dispatches to [`run_mcp_server`] before anything else starts.
//! The tool list / instructions / protocol come from `mcp_tools.json`, generated from the JS file by
//! `node rust-host/tests/contract-s10-ai.cjs --gen` (the contract test fails when it is stale).
//! Known differences: serverInfo.version is the host's `CARGO_PKG_VERSION` (JS: the copied script's app version, the
//! same number in a release); the relay request carries `Connection: close` (Node: keep-alive); network error texts other
//! than "connection refused" / timeout are Rust's; a JSON line with a lone UTF-16 surrogate escape is a parse error
//! (serde_json), JSON.parse accepted it; a `null` message is ignored (Node crashed on it with an unhandled rejection).
use super::ai_common::{js_json, js_str, truthy};
use serde_json::{json, Value};
use std::io::{BufRead as _, Read as _, Write as _};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

struct Spec {
    protocol: String,
    instructions: String,
    tools: Vec<Value>,
}
fn spec() -> &'static Spec {
    static S: OnceLock<Spec> = OnceLock::new();
    S.get_or_init(|| {
        let v: Value = serde_json::from_str(include_str!("mcp_tools.json")).expect("mcp_tools.json");
        Spec {
            protocol: v["protocol"].as_str().unwrap_or("2025-06-18").to_string(),
            instructions: v["instructions"].as_str().unwrap_or("").to_string(),
            tools: v["tools"].as_array().cloned().unwrap_or_default(),
        }
    })
}

/// `require('./mcp-server.cjs').TOOLS`
pub fn tools() -> &'static [Value] {
    &spec().tools
}

fn bridge_file() -> String {
    if let Some(f) = std::env::var("OPENALGO_BRIDGE_FILE").ok().filter(|s| !s.is_empty()) {
        return f;
    }
    let base = std::env::var("APPDATA").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| format!("{}\\.config", super::ai_common::home().to_string_lossy()));
    format!("{base}\\openalgo-desktop\\agent-bridge.json")
}

/// HTTP/1.1 response body after the head: Content-Length, chunked, or until close.
fn read_body(stream: &mut impl std::io::Read, head: &str, mut rest: Vec<u8>) -> std::io::Result<Vec<u8>> {
    let lower = head.to_ascii_lowercase();
    let header = |name: &str| lower.split("\r\n").find_map(|l| l.strip_prefix(&format!("{name}:")).map(|v| v.trim().to_string()));
    if header("transfer-encoding").is_some_and(|v| v.contains("chunked")) {
        let mut out = vec![];
        loop {
            while !rest.windows(2).any(|w| w == b"\r\n") {
                let mut b = [0u8; 8192];
                let n = stream.read(&mut b)?;
                if n == 0 {
                    return Ok(out);
                }
                rest.extend_from_slice(&b[..n]);
            }
            let i = rest.windows(2).position(|w| w == b"\r\n").unwrap();
            let size = usize::from_str_radix(String::from_utf8_lossy(&rest[..i]).split(';').next().unwrap_or("").trim(), 16).unwrap_or(0);
            rest.drain(..i + 2);
            if size == 0 || size > 256 * 1024 * 1024 {
                return Ok(out); // a size no reply of our own app has: stop reading
            }
            while rest.len() < size + 2 {
                let mut b = [0u8; 8192];
                let n = stream.read(&mut b)?;
                if n == 0 {
                    out.extend_from_slice(&rest[..rest.len().min(size)]);
                    return Ok(out);
                }
                rest.extend_from_slice(&b[..n]);
            }
            out.extend_from_slice(&rest[..size]);
            rest.drain(..size + 2);
        }
    }
    if let Some(n) = header("content-length").and_then(|v| v.parse::<usize>().ok()) {
        while rest.len() < n {
            let mut b = [0u8; 8192];
            let k = stream.read(&mut b)?;
            if k == 0 {
                break;
            }
            rest.extend_from_slice(&b[..k]);
        }
        rest.truncate(n);
        return Ok(rest);
    }
    stream.read_to_end(&mut rest)?;
    Ok(rest)
}

/// `callApp(name, args)`: POST /tool to the relay; Ok(data) (None = undefined) or Err(message).
fn call_app(name: &str, args: Option<&Value>) -> Result<Option<Value>, String> {
    let file = bridge_file();
    let info: Value = std::fs::read_to_string(&file)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .ok_or_else(|| format!("Penny Chart가 실행 중이 아닙니다. 앱을 먼저 실행하세요. ({file})"))?;
    // `http.request({port: undefined})` means port 80
    let port = info.get("port").map(|p| js_str(Some(p))).filter(|p| p != "null").unwrap_or_else(|| "80".into());
    let token = js_str(info.get("token"));
    let args = if truthy(args) { args.cloned().unwrap() } else { json!({}) };
    let body = js_json(&json!({"name": name, "args": args}), None);
    let not_running = || "Penny Chart가 실행 중이 아닙니다. 앱을 먼저 실행하세요.".to_string();
    let addr: std::net::SocketAddr = format!("127.0.0.1:{port}").parse().map_err(|_| not_running())?;
    let mut s = std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(60)).map_err(|e| match e.kind() {
        std::io::ErrorKind::ConnectionRefused => not_running(),
        std::io::ErrorKind::TimedOut => "앱 응답 시간 초과".to_string(),
        _ => e.to_string(),
    })?;
    let _ = s.set_read_timeout(Some(Duration::from_secs(60)));
    let _ = s.set_write_timeout(Some(Duration::from_secs(60)));
    let mut head = format!(
        "POST /tool HTTP/1.1\r\ncontent-type: application/json\r\ncontent-length: {}\r\nauthorization: Bearer {token}\r\n",
        body.len()
    );
    if let Some(w) = std::env::var("OPENALGO_TARGET_WINDOW").ok().filter(|s| !s.is_empty()) {
        head.push_str(&format!("x-openalgo-window: {w}\r\n"));
    }
    head.push_str(&format!("Host: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"));
    let io = |e: std::io::Error| if matches!(e.kind(), std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock) { "앱 응답 시간 초과".to_string() } else { e.to_string() };
    s.write_all(head.as_bytes()).map_err(io)?;
    s.write_all(body.as_bytes()).map_err(io)?;
    let mut buf = vec![];
    let split = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i;
        }
        let mut b = [0u8; 8192];
        let n = s.read(&mut b).map_err(io)?;
        if n == 0 {
            return Err("socket hang up".into());
        }
        buf.extend_from_slice(&b[..n]);
    };
    let head_text = String::from_utf8_lossy(&buf[..split]).to_string();
    let data = read_body(&mut s, &head_text, buf[split + 4..].to_vec()).map_err(io)?;
    let text = String::from_utf8_lossy(&data);
    let unreadable = || "앱 응답을 읽지 못했습니다.".to_string();
    let r: Value = serde_json::from_str(&text).map_err(|_| unreadable())?;
    if r.is_null() {
        return Err(unreadable());
    }
    if truthy(r.get("ok")) {
        Ok(r.get("data").cloned())
    } else {
        Err(if truthy(r.get("error")) { js_str(r.get("error")) } else { "앱 오류".into() })
    }
}

type Out = Arc<Mutex<std::io::Stdout>>;
fn send(out: &Out, msg: &Value) {
    let mut o = out.lock().unwrap();
    let _ = o.write_all(format!("{}\n", js_json(msg, None)).as_bytes());
    let _ = o.flush();
}
fn reply_err(out: &Out, id: &Value, code: Value, message: String) {
    send(out, &json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}));
}

fn handle(out: &Out, msg: Value, version: &str) {
    let Some(o) = msg.as_object() else { return };
    let Some(id) = o.get("id").cloned() else { return }; // notifications need no reply
    let method = o.get("method");
    let params = o.get("params");
    let pget = |k: &str| params.and_then(|p| p.as_object()).and_then(|p| p.get(k));
    match method.and_then(|m| m.as_str()) {
        Some("initialize") => {
            let pv = pget("protocolVersion").filter(|v| truthy(Some(v))).cloned().unwrap_or_else(|| json!(spec().protocol));
            send(out, &json!({"jsonrpc": "2.0", "id": id, "result": {"protocolVersion": pv, "capabilities": {"tools": {}},
                "serverInfo": {"name": "openalgo-desktop", "version": version}, "instructions": spec().instructions}}));
        }
        Some("ping") => send(out, &json!({"jsonrpc": "2.0", "id": id, "result": {}})),
        Some("tools/list") => send(out, &json!({"jsonrpc": "2.0", "id": id, "result": {"tools": tools()}})),
        Some("tools/call") => {
            let name = pget("name").cloned();
            let args = pget("arguments").cloned();
            let known = name.as_ref().and_then(|n| n.as_str()).filter(|n| tools().iter().any(|t| t["name"] == *n)).map(String::from);
            let Some(name) = known else {
                return reply_err(out, &id, json!(-32602), format!("알 수 없는 도구: {}", js_str(name.as_ref())));
            };
            let out = out.clone();
            // `void handle(m)`: calls run concurrently, answers in completion order
            std::thread::spawn(move || {
                let result = match call_app(&name, args.as_ref()) {
                    Ok(data) if name == "screenshot" => {
                        if data.as_ref().is_none_or(|d| d.is_null()) {
                            let what = if data.is_none() { "undefined" } else { "null" };
                            json!({"isError": true, "content": [{"type": "text", "text": format!("Cannot read properties of {what} (reading 'png')")}]})
                        } else {
                            let d = data.unwrap();
                            let mut img = json!({"type": "image"});
                            if let Some(p) = d.get("png") {
                                img["data"] = p.clone();
                            }
                            img["mimeType"] = json!("image/png");
                            json!({"content": [img, {"type": "text", "text": format!("캡처 크기 {}x{}", js_str(d.get("width")), js_str(d.get("height")))}]})
                        }
                    }
                    Ok(data) => {
                        let mut item = json!({"type": "text"});
                        if let Some(d) = data {
                            item["text"] = json!(js_json(&d, Some(1)));
                        }
                        json!({"content": [item]})
                    }
                    Err(e) => json!({"isError": true, "content": [{"type": "text", "text": e}]}),
                };
                send(&out, &json!({"jsonrpc": "2.0", "id": id, "result": result}));
            });
        }
        _ => reply_err(out, &id, json!(-32601), format!("지원하지 않는 메서드: {}", js_str(method))),
    }
}

/// `penny-chart-rust.exe --mcp-server`: serve stdin/stdout until stdin ends (then exit 0 at once, like the JS
/// `process.stdin.on('end',()=>process.exit(0))`; calls still running are dropped). Returns the exit code.
pub fn run_mcp_server(_args: Vec<String>) -> i32 {
    let version = env!("CARGO_PKG_VERSION");
    let out: Out = Arc::new(Mutex::new(std::io::stdout()));
    let stdin = std::io::stdin();
    let mut input = stdin.lock();
    let mut raw = Vec::new();
    loop {
        raw.clear();
        match input.read_until(b'\n', &mut raw) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        if raw.last() != Some(&b'\n') {
            break; // a last line without '\n' is never handled by the JS either
        }
        raw.pop();
        let text = String::from_utf8_lossy(&raw);
        let line = super::ui_common::js_trim(&text);
        if line.is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(line) {
            Err(_) => send(&out, &json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": "Parse error"}})),
            Ok(Value::Array(a)) => {
                for m in a {
                    handle(&out, m, version);
                }
            }
            Ok(m) => handle(&out, m, version),
        }
    }
    let _ = out.lock().map(|mut o| o.flush());
    0
}
