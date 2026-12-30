//! Shared HTTP client for the modules ported from the main process (stage 2+): replaces Node `fetch` / `https.request`.
//! With `PENNY_HTTP_REPLAY=<dir>` no network is used: answers come from the fixture files that
//! `rust-host/tests/_http-replay.cjs` records, so a contract test feeds the JS original and the Rust port identical bytes.
use std::collections::BTreeMap;
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use base64::Engine as _;
use sha2::{Digest, Sha256};

pub type Error = anyhow::Error;

#[derive(Debug, Clone)]
pub struct Response {
    pub status: u16,
    /// lower-case names; repeated headers joined with ", " like Node
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
    pub url: String,
    /// every Set-Cookie header on its own (joining them with ", " is ambiguous: Expires holds a comma); Node: `headers.getSetCookie()`
    pub set_cookies: Vec<String>,
}

impl Response {
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
    pub fn json(&self) -> Result<serde_json::Value> {
        serde_json::from_slice(&self.body).with_context(|| format!("invalid JSON from {}", self.url))
    }
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(&name.to_ascii_lowercase()).map(String::as_str)
    }
}

#[derive(Debug, Clone, Default)]
pub struct Request {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
    /// 0 = no timeout (Node fetch default)
    pub timeout_ms: u64,
    /// true = hand back a 3xx as it is (fetch `redirect: 'manual'`)
    pub no_redirect: bool,
}

impl Request {
    pub fn get(url: impl Into<String>) -> Self {
        Request { method: "GET".into(), url: url.into(), ..Default::default() }
    }
    pub fn post(url: impl Into<String>, body: impl Into<Vec<u8>>) -> Self {
        Request { method: "POST".into(), url: url.into(), body: Some(body.into()), ..Default::default() }
    }
    pub fn header(mut self, k: impl Into<String>, v: impl Into<String>) -> Self {
        self.headers.push((k.into(), v.into()));
        self
    }
    pub fn timeout(mut self, ms: u64) -> Self {
        self.timeout_ms = ms;
        self
    }
    pub fn manual_redirect(mut self) -> Self {
        self.no_redirect = true;
        self
    }
}

/// Same key as `_http-replay.cjs` keyOf(): sha256(METHOD + ' ' + url + '\n' + base64(body or ""))
pub fn replay_key(method: &str, url: &str, body: Option<&[u8]>) -> String {
    let b64 = body.map(|b| base64::engine::general_purpose::STANDARD.encode(b)).unwrap_or_default();
    let mut h = Sha256::new();
    h.update(format!("{} {}\n{}", method.to_ascii_uppercase(), url, b64).as_bytes());
    hex(&h.finalize())
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn replay(dir: &str, req: &Request) -> Result<Response> {
    let key = replay_key(&req.method, &req.url, req.body.as_deref());
    let file = std::path::Path::new(dir).join(format!("{key}.json"));
    let text = std::fs::read_to_string(&file).map_err(|_| anyhow!("replay: no fixture for {} {}", req.method.to_ascii_uppercase(), req.url))?;
    let v: serde_json::Value = serde_json::from_str(&text)?;
    let mut headers = BTreeMap::new();
    if let Some(o) = v.get("headers").and_then(|h| h.as_object()) {
        for (k, val) in o {
            headers.insert(k.to_ascii_lowercase(), val.as_str().unwrap_or_default().to_string());
        }
    }
    let body = base64::engine::general_purpose::STANDARD.decode(v.get("bodyB64").and_then(|b| b.as_str()).unwrap_or(""))?;
    // the recorder stores one value per header name, so a recorded Set-Cookie is one cookie (same as the JS replay's getSetCookie)
    let set_cookies = headers.get("set-cookie").map(|c| vec![c.clone()]).unwrap_or_default();
    Ok(Response { status: v.get("status").and_then(|s| s.as_u64()).unwrap_or(0) as u16, headers, body, url: req.url.clone(), set_cookies })
}

/// What Node's fetch sends when the caller sets no User-Agent. Some servers refuse a request without one (mk.co.kr and
/// hankyung.com: 403, Coinbase: 400). A User-Agent header of the request itself wins.
const UA: &str = "node";

fn client_manual() -> &'static reqwest::Client {
    static C: OnceLock<reqwest::Client> = OnceLock::new();
    C.get_or_init(|| reqwest::Client::builder().user_agent(UA).redirect(reqwest::redirect::Policy::none()).build().expect("http client"))
}

fn client() -> &'static reqwest::Client {
    static C: OnceLock<reqwest::Client> = OnceLock::new();
    C.get_or_init(|| {
        reqwest::Client::builder()
            .user_agent(UA)
            // Node fetch (undici) follows redirects and decompresses gzip/br/deflate; match it
            .redirect(reqwest::redirect::Policy::limited(20))
            .build()
            .expect("http client")
    })
}

/// [`send`] with the body of a 2xx answer written to `to` as it arrives (a large file never sits in memory); the returned
/// `body` is then empty. `chunk(piece, received)` runs before each piece is written; its Err ends the transfer.
pub async fn send_to_file<E: From<anyhow::Error>>(req: Request, to: &std::path::Path, accept: impl FnOnce(&Response) -> Result<(), E>, mut chunk: impl FnMut(&[u8], u64) -> Result<(), E>) -> Result<Response, E> {
    use std::io::Write as _;
    let mut r = open(&req).await?;
    let head = head_of(&r);
    accept(&head)?;
    let mut f = std::fs::File::create(to).map_err(anyhow::Error::from)?;
    let mut received = 0u64;
    while let Some(b) = r.chunk().await.map_err(anyhow::Error::from)? {
        received += b.len() as u64;
        chunk(&b, received)?;
        f.write_all(&b).map_err(anyhow::Error::from)?;
    }
    f.sync_all().map_err(anyhow::Error::from)?;
    Ok(head)
}

/// Sends one request. Network errors become Err (like a rejected fetch); HTTP error statuses are Ok (check `ok()`).
pub async fn send(req: Request) -> Result<Response> {
    if let Ok(dir) = std::env::var("PENNY_HTTP_REPLAY") {
        if !dir.is_empty() {
            return replay(&dir, &req);
        }
    }
    let r = open(&req).await?;
    let mut out = head_of(&r);
    out.body = r.bytes().await?.to_vec();
    Ok(out)
}

async fn open(req: &Request) -> Result<reqwest::Response> {
    let method = reqwest::Method::from_bytes(req.method.to_ascii_uppercase().as_bytes())?;
    let mut b = if req.no_redirect { client_manual() } else { client() }.request(method, &req.url);
    for (k, v) in &req.headers {
        b = b.header(k.as_str(), v.as_str());
    }
    if let Some(body) = &req.body {
        b = b.body(body.clone());
    }
    if req.timeout_ms > 0 {
        b = b.timeout(Duration::from_millis(req.timeout_ms));
    }
    b.send().await.with_context(|| format!("fetch failed: {}", req.url))
}

/// Everything but the body.
fn head_of(r: &reqwest::Response) -> Response {
    let status = r.status().as_u16();
    let url = r.url().to_string();
    let set_cookies: Vec<String> = r.headers().get_all("set-cookie").iter().map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned()).collect();
    let mut headers: BTreeMap<String, String> = BTreeMap::new();
    for (k, v) in r.headers() {
        let v = String::from_utf8_lossy(v.as_bytes()).into_owned();
        headers.entry(k.as_str().to_ascii_lowercase()).and_modify(|e| { e.push_str(", "); e.push_str(&v); }).or_insert(v);
    }
    Response { status, headers, body: Vec::new(), url, set_cookies }
}

/// GET returning parsed JSON; non-2xx is an error with the status in the message ("HTTP 429").
pub async fn get_json(url: &str, headers: &[(&str, &str)], timeout_ms: u64) -> Result<serde_json::Value> {
    let mut r = Request::get(url).timeout(timeout_ms);
    for (k, v) in headers {
        r = r.header(*k, *v);
    }
    let res = send(r).await?;
    if !res.ok() {
        return Err(anyhow!("HTTP {}", res.status));
    }
    res.json()
}

/// Encodes query parameters the way `new URLSearchParams(obj).toString()` does (spaces as '+').
pub fn query(params: &[(&str, String)]) -> String {
    params
        .iter()
        .map(|(k, v)| format!("{}={}", form_encode(k), form_encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

fn form_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'*' | b'-' | b'.' | b'_' => out.push(b as char),
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn key_matches_js() {
        // node -e "require('crypto').createHash('sha256').update('GET https://example.com/?q=1\n').digest('hex')"
        assert_eq!(replay_key("get", "https://example.com/?q=1", None), "24b22dae283b743dd081737733098d9ecf2fc151f2c66712b05c091edf753f1b");
        assert_eq!(query(&[("a b", "c&d".into()), ("x", "~".into())]), "a+b=c%26d&x=%7E");
    }
}
