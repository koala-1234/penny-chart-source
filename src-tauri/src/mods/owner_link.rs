//! Port of `owner-link.cjs`: the PC joins the phone that owns the connection (phone shows six digits; SRP over
//! them, HTTPS to the phone on port 39231 with its self-signed certificate pinned by SHA-256 fingerprint).
//! No IPC channels of its own: lan-sync's `lan-sync:joinOwner` calls `join_owner`.
//!
//! Pub API for the lan-sync port:
//! - `join_owner(&impl OwnerSync, &digits_value) -> Result<Value /*{ok:true,name}*/, String>`; `OwnerSync` is what
//!   the JS reads from the `LanSync` object (`ownerJoining`, `start()`, `host`, `fingerprint`, `port`, `name`,
//!   `androidOwnsConnections()`, `saved.devices` + `unseal(secret)`, `sameModel(name)`, `bootstrap({byOwner:true,expectedInstallId})`).
//! - `discover(host)`, `request(host, path, body, peer)`, `seal(value, key_hex, aad)`: same as the JS exports.
//! Same request bodies (JSON.stringify bytes), same AES-GCM ciphertexts for the same random bytes, same messages.
//!
//! Known differences: transport errors (refused / TLS / bad JSON) carry Rust texts instead of Node's
//! (`ECONNREFUSED ...`, `Unexpected token ...`); they only surface as the last error of `join_owner` when every phone
//! failed. HTTP headers are written by hand (`Host`, `Content-Type`, `Content-Length`, `Connection: close`); the body
//! is the same. Certificates are read with a small DER reader (validity only); the PEM in a discover reply is the
//! same text as Node's `X509Certificate.toString()`.
use super::main_locale::l;
use super::sec_common::{b64, gcm_open, gcm_seal, hex, node_b64_decode, node_hex_decode, now_ms, random_bytes, stringify};
use super::srp::{client, Session};
use crate::jsutil::js_string;
use serde_json::{json, Map, Value};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub const PORT: u16 = 39231;
type R<T> = Result<T, String>;
pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

// ---------------- TLS (accept any certificate like `rejectUnauthorized:false`; the pin is checked after) ----------------

#[derive(Debug)]
struct AnyCert(Arc<rustls::crypto::CryptoProvider>);
impl rustls::client::danger::ServerCertVerifier for AnyCert {
    fn verify_server_cert(
        &self,
        _: &rustls::pki_types::CertificateDer<'_>,
        _: &[rustls::pki_types::CertificateDer<'_>],
        _: &rustls::pki_types::ServerName<'_>,
        _: &[u8],
        _: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        m: &[u8],
        c: &rustls::pki_types::CertificateDer<'_>,
        d: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(m, c, d, &self.0.signature_verification_algorithms)
    }
    fn verify_tls13_signature(
        &self,
        m: &[u8],
        c: &rustls::pki_types::CertificateDer<'_>,
        d: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(m, c, d, &self.0.signature_verification_algorithms)
    }
    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

fn tls_config() -> Arc<rustls::ClientConfig> {
    static C: std::sync::OnceLock<Arc<rustls::ClientConfig>> = std::sync::OnceLock::new();
    C.get_or_init(|| {
        #[allow(deprecated)] // the ring provider without post-quantum kx is what reqwest here uses too
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let cfg = rustls::ClientConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .expect("tls versions")
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AnyCert(provider)))
            .with_no_client_auth();
        Arc::new(cfg)
    })
    .clone()
}

// ---------------- certificate helpers ----------------

pub fn fingerprint(der: &[u8]) -> String {
    use sha2::Digest as _;
    hex(&sha2::Sha256::digest(der))
}

/// `new X509Certificate(raw).toString()`
pub fn pem(der: &[u8]) -> String {
    let b = b64(der);
    let mut out = String::from("-----BEGIN CERTIFICATE-----\n");
    for chunk in b.as_bytes().chunks(64) {
        out.push_str(std::str::from_utf8(chunk).unwrap());
        out.push('\n');
    }
    out.push_str("-----END CERTIFICATE-----\n");
    out
}

/// DER TLV at `p`: (tag, content start, content end)
fn tlv(d: &[u8], p: usize) -> Option<(u8, usize, usize)> {
    let tag = *d.get(p)?;
    let l0 = *d.get(p + 1)? as usize;
    let (len, start) = if l0 < 0x80 {
        (l0, p + 2)
    } else {
        let n = l0 & 0x7f;
        if n == 0 || n > 4 {
            return None;
        }
        let mut len = 0usize;
        for i in 0..n {
            len = (len << 8) | *d.get(p + 2 + i)? as usize;
        }
        (len, p + 2 + n)
    };
    (start + len <= d.len()).then_some((tag, start, start + len))
}

fn der_time(tag: u8, s: &[u8]) -> Option<f64> {
    let s = std::str::from_utf8(s).ok()?;
    let (y, rest) = if tag == 0x17 {
        let yy: i64 = s.get(0..2)?.parse().ok()?;
        (if yy < 50 { 2000 + yy } else { 1900 + yy }, &s[2..])
    } else {
        (s.get(0..4)?.parse().ok()?, &s[4..])
    };
    let n = |i: usize| -> Option<i64> { rest.get(i..i + 2)?.parse().ok() };
    let (mo, d, h, mi, se) = (n(0)?, n(2)?, n(4)?, n(6)?, n(8).unwrap_or(0));
    // days from civil (Howard Hinnant)
    let (y2, m2) = if mo <= 2 { (y - 1, mo + 9) } else { (y, mo - 3) };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let doy = (153 * m2 + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some(((days * 86400 + h * 3600 + mi * 60 + se) * 1000) as f64)
}

/// (validFrom, validTo) in ms
pub fn validity(der: &[u8]) -> Option<(f64, f64)> {
    let (_, c0, _) = tlv(der, 0)?; // Certificate
    let (_, t0, _) = tlv(der, c0)?; // TBSCertificate
    let mut p = t0;
    let (tag, _, e) = tlv(der, p)?;
    if tag == 0xa0 {
        p = e; // version
    }
    for _ in 0..3 {
        p = tlv(der, p)?.2; // serial, signature, issuer
    }
    let (_, v0, _) = tlv(der, p)?; // Validity
    let (t1, a, b) = tlv(der, v0)?;
    let (t2, c, d) = tlv(der, b)?;
    Some((der_time(t1, &der[a..b])?, der_time(t2, &der[c..d])?))
}

fn expired(der: &[u8]) -> bool {
    let now = now_ms();
    match validity(der) {
        Some((from, to)) => to < now || from > now,
        None => true,
    }
}

// ---------------- HTTP over TLS ----------------

async fn exchange(host: &str, path: &str, data: Option<&[u8]>, peer_fp: Option<&str>) -> R<(u16, Vec<u8>, Vec<u8>)> {
    let tcp = tokio::net::TcpStream::connect((host, PORT)).await.map_err(|e| e.to_string())?;
    let name = rustls::pki_types::ServerName::try_from(host.to_string()).map_err(|e| e.to_string())?;
    let mut tls = tokio_rustls::TlsConnector::from(tls_config()).connect(name, tcp).await.map_err(|e| e.to_string())?;
    let cert = tls.get_ref().1.peer_certificates().and_then(|c| c.first()).map(|c| c.to_vec()).unwrap_or_default();
    if let Some(fp) = peer_fp {
        // pinned agent: checked right after the handshake, before any request byte is sent
        if fingerprint(&cert) != fp || expired(&cert) {
            return Err(l("ui.9e64299f5237"));
        }
    }
    let mut req = format!("{} {} HTTP/1.1\r\n", if data.is_some() { "POST" } else { "GET" }, path);
    if let Some(d) = data {
        req.push_str(&format!("Content-Type: application/json\r\nContent-Length: {}\r\n", d.len()));
    }
    req.push_str(&format!("Host: {host}:{PORT}\r\nConnection: close\r\n\r\n"));
    let mut out = req.into_bytes();
    if let Some(d) = data {
        out.extend_from_slice(d);
    }
    tls.write_all(&out).await.map_err(|e| e.to_string())?;
    tls.flush().await.map_err(|e| e.to_string())?;
    // read the head
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let head_end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        if buf.len() > 65536 {
            return Err("Parse Error: Header overflow".into());
        }
        let n = tls.read(&mut tmp).await.map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("socket hang up".into());
        }
        buf.extend_from_slice(&tmp[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let status: u16 = head.split_whitespace().nth(1).and_then(|s| s.parse().ok()).ok_or("Parse Error")?;
    let header = |k: &str| {
        head.lines().skip(1).find_map(|line| {
            let (a, b) = line.split_once(':')?;
            a.trim().eq_ignore_ascii_case(k).then(|| b.trim().to_string())
        })
    };
    let chunked = header("transfer-encoding").is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));
    let clen: Option<usize> = header("content-length").and_then(|v| v.parse().ok());
    let mut raw = buf[head_end..].to_vec();
    let too_big = || l("ui.6b8098ac3f58");
    // body bytes as Node's 'data' events count them (after de-chunking), limit 16384
    let mut body = Vec::new();
    if chunked {
        let mut pos = 0;
        loop {
            // need a size line
            let line_end = loop {
                if let Some(i) = raw[pos..].windows(2).position(|w| w == b"\r\n") {
                    break pos + i;
                }
                if raw.len() - pos > 16384 {
                    return Err(too_big());
                }
                let n = tls.read(&mut tmp).await.map_err(|e| e.to_string())?;
                if n == 0 {
                    return Err("aborted".into());
                }
                raw.extend_from_slice(&tmp[..n]);
            };
            let size_txt = String::from_utf8_lossy(&raw[pos..line_end]).to_string();
            let size = usize::from_str_radix(size_txt.split(';').next().unwrap_or("").trim(), 16).map_err(|_| "Parse Error: Invalid character in chunk size".to_string())?;
            pos = line_end + 2;
            if size == 0 {
                break;
            }
            // any device on the LAN can answer the discovery: check before adding (a wrapped sum panicked)
            if size > 16384usize.saturating_sub(body.len()) {
                return Err(too_big());
            }
            while raw.len() < pos + size + 2 {
                let n = tls.read(&mut tmp).await.map_err(|e| e.to_string())?;
                if n == 0 {
                    return Err("aborted".into());
                }
                raw.extend_from_slice(&tmp[..n]);
            }
            body.extend_from_slice(&raw[pos..pos + size]);
            if body.len() > 16384 {
                return Err(too_big());
            }
            pos += size + 2;
        }
    } else {
        loop {
            if let Some(n) = clen {
                if raw.len() >= n {
                    raw.truncate(n);
                    break;
                }
            }
            if raw.len() > 16384 {
                return Err(too_big());
            }
            let n = match tls.read(&mut tmp).await {
                Ok(n) => n,
                // phones often close without close_notify; with a known length that is an abort, without it the end
                Err(e) if clen.is_none() && e.kind() == std::io::ErrorKind::UnexpectedEof => 0,
                Err(e) => return Err(e.to_string()),
            };
            if n == 0 {
                if clen.is_some() {
                    return Err("aborted".into());
                }
                break;
            }
            raw.extend_from_slice(&tmp[..n]);
        }
        if raw.len() > 16384 {
            return Err(too_big());
        }
        body = raw;
    }
    Ok((status, body, cert))
}

fn null_read(k: &str) -> String {
    format!("Cannot read properties of null (reading '{k}')")
}

/// `request(host, path, body, peer)`: GET without body, POST JSON with one; `peer` = a discover reply (its `fp` is pinned).
pub async fn request(host: &str, path: &str, body: Option<&Value>, peer: Option<&Value>) -> R<Value> {
    let data = body.map(|b| stringify(b).into_bytes());
    let peer_fp = peer.map(|p| p.get("fp").map(js_string).unwrap_or_else(|| "undefined".into()));
    let ms = if peer.is_some() { 30000 } else { 900 };
    let (status, raw, cert) = tokio::time::timeout(Duration::from_millis(ms), exchange(host, path, data.as_deref(), peer_fp.as_deref()))
        .await
        .map_err(|_| l("ui.98839725c809"))??;
    let text = String::from_utf8_lossy(&raw);
    let value: Value = serde_json::from_str(&text).map_err(|e| format!("Unexpected JSON: {e}"))?;
    if status != 200 {
        if value.is_null() {
            return Err(null_read("error"));
        }
        let e = value.get("error").filter(|e| !falsy(e));
        return Err(e.map(js_string).unwrap_or_else(|| l("ui.c456838a9fcc")));
    }
    if peer.is_some() {
        return Ok(value);
    }
    if expired(&cert) {
        return Err(l("ui.a10220405b3c"));
    }
    if value.is_null() {
        return Err(null_read("app"));
    }
    if value.get("app") != Some(&json!("penny-owner-v1")) || value.get("fp") != Some(&json!(fingerprint(&cert))) {
        return Err(l("ui.a10220405b3c"));
    }
    let mut m = match value {
        Value::Object(m) => m,
        _ => Map::new(), // unreachable: app/fp matched
    };
    m.insert("host".into(), json!(host));
    m.insert("cert".into(), json!(pem(&cert)));
    Ok(Value::Object(m))
}

fn falsy(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::Bool(b) => !b,
        Value::Number(n) => n.as_f64().is_none_or(|f| f == 0.0),
        Value::String(s) => s.is_empty(),
        _ => false,
    }
}

/// `discover(host)`: every other address of the /24 (32 at a time, 900 ms each), at most 8 phones.
pub async fn discover(host: &str) -> Vec<Value> {
    let prefix = host.rfind('.').map(|i| host[..=i].to_string()).unwrap_or_default();
    let jobs: Vec<String> = (1..=254).map(|i| format!("{prefix}{i}")).filter(|x| x != host).collect();
    let jobs = Arc::new(std::sync::Mutex::new(jobs.into_iter()));
    let found = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut workers = Vec::new();
    for _ in 0..32 {
        let (jobs, found) = (jobs.clone(), found.clone());
        workers.push(tokio::spawn(async move {
            loop {
                let next = jobs.lock().unwrap().next();
                let Some(target) = next else { break };
                if let Ok(p) = request(&target, "/owner/discover", None, None).await {
                    let mut f = found.lock().unwrap();
                    if f.len() < 8 {
                        f.push(p);
                    }
                }
            }
        }));
    }
    for w in workers {
        let _ = w.await;
    }
    let v = found.lock().unwrap().clone();
    v
}

/// `seal(value, key, aad)` -> `{iv, sealed}` (base64; sealed = ciphertext || tag)
pub fn seal(value: &Value, key_hex: &str, aad: &str) -> R<Value> {
    let iv = random_bytes(12);
    let sealed = gcm_seal(&node_hex_decode(key_hex), &iv, aad.as_bytes(), stringify(value).as_bytes())?;
    Ok(json!({"iv": b64(&iv), "sealed": b64(&sealed)}))
}

fn open(reply: &Value, a_public: &str, session: &Session, identity: &str, id: &str) -> R<Value> {
    let proof = reply.get("proof").and_then(|v| v.as_str()).ok_or("Server provided session proof is invalid")?;
    client::verify_session(a_public, session, proof)?;
    let b = node_b64_decode(&reply.get("sealed").map(js_string).unwrap_or_else(|| "undefined".into()));
    let iv = node_b64_decode(&reply.get("iv").map(js_string).unwrap_or_else(|| "undefined".into()));
    if iv.len() != 12 || b.len() < 16 || b.len() > 8192 {
        return Err(l("ui.6b8098ac3f58"));
    }
    let plain = gcm_open(&node_hex_decode(&session.key), &iv, format!("{identity}:{id}").as_bytes(), &b)?;
    serde_json::from_slice(&plain).map_err(|e| format!("Unexpected JSON: {e}"))
}

/// What `joinOwner` uses from the LanSync object (implemented by the lan-sync port).
pub trait OwnerSync: Send + Sync {
    fn owner_joining(&self) -> bool;
    fn set_owner_joining(&self, v: bool);
    fn start(&self) -> BoxFut<'_, R<()>>;
    /// `sync.host` (the PC's LAN address; discover scans its /24)
    fn host(&self) -> String;
    fn fingerprint(&self) -> Value;
    fn port(&self) -> Value;
    fn name(&self) -> Value;
    fn android_owns_connections(&self) -> bool;
    /// `sync.saved.devices.find(d=>d.id===id)` -> Some(`sync.unseal(d.secret)`) (the base64 text), None when absent.
    fn device_secret(&self, id: &Value) -> Option<R<String>>;
    fn same_model(&self, name: &Value) -> bool;
    /// `sync.bootstrap({byOwner:true, expectedInstallId})` -> the QR bootstrap object
    fn bootstrap(&self, expected_install_id: Value) -> BoxFut<'_, R<Value>>;
}

/// `joinOwner(sync, digits)`
pub async fn join_owner(sync: &dyn OwnerSync, digits: &Value) -> R<Value> {
    // only a string of six digits (the renderer sends the trimmed input text); a number such as 123456 used to pass
    // the JS regex test and open the LAN server (owner-link.cjs joinOwner, same rule)
    let d = match digits { Value::String(s) => s.clone(), _ => String::new() };
    if !(d.len() == 6 && d.bytes().all(|b| b.is_ascii_digit())) {
        return Err(l("ui.41f813023e74"));
    }
    if sync.owner_joining() {
        return Err(l("ui.a75ba3dbe40d"));
    }
    sync.set_owner_joining(true);
    let r = join_inner(sync, &d).await;
    sync.set_owner_joining(false);
    r
}

async fn join_inner(sync: &dyn OwnerSync, digits: &str) -> R<Value> {
    sync.start().await?;
    let phones = discover(&sync.host()).await;
    if phones.is_empty() {
        return Err(l("ui.baac31f9fe78"));
    }
    let mut last = l("ui.2e6839e8a41d");
    for phone in &phones {
        match join_one(sync, digits, phone).await {
            Ok(v) => return Ok(v),
            Err(e) => {
                if !e.is_empty() {
                    last = e;
                }
            }
        }
    }
    Err(last)
}

fn get_s(v: &Value, k: &str) -> R<String> {
    match v.get(k) {
        Some(Value::String(s)) => Ok(s.clone()),
        Some(x) if !v.is_null() => Ok(js_string(x)),
        _ if v.is_null() => Err(null_read(k)),
        _ => Ok("undefined".into()),
    }
}

async fn join_one(sync: &dyn OwnerSync, digits: &str, phone: &Value) -> R<Value> {
    let phone_fp = get_s(phone, "fp")?;
    let phone_host = get_s(phone, "host")?;
    let identity = format!("penny-owner-v1:{phone_fp}");
    let e = client::generate_ephemeral();
    let start_body = json!({"A": e.public, "pc": {"fp": sync.fingerprint(), "port": sync.port(), "name": sync.name()}});
    let b = request(&phone_host, "/owner/start", Some(&start_body), Some(phone)).await?;
    if b.is_null() {
        return Err(null_read("B"));
    }
    let salt = get_s(&b, "salt")?;
    let s = client::derive_session(&e.secret, &get_s(&b, "B")?, &salt, &identity, &client::derive_private_key(&salt, &identity, digits)?)?;
    let mut fin = Map::new();
    if let Some(x) = b.get("session") {
        fin.insert("session".into(), x.clone());
    }
    fin.insert("proof".into(), json!(s.proof));
    let reply = request(&phone_host, "/owner/finish", Some(&Value::Object(fin)), Some(phone)).await?;
    if reply.is_null() {
        return Err(null_read("proof"));
    }
    let sid = get_s(&b, "session")?;
    let owner = open(&reply, &e.public, &s, &identity, &sid)?;
    if owner.is_null() {
        return Err(null_read("existingId"));
    }
    let ticket = get_s(&owner, "ticket")?;
    if sync.android_owns_connections() {
        let existing = owner.get("existingId").cloned().unwrap_or(Value::Null);
        let auth = owner.get("auth").cloned().unwrap_or(Value::Null);
        if !falsy(&existing) || !falsy(&auth) {
            let secret = sync.device_secret(&existing);
            let (Some(secret), false) = (secret, falsy(&auth)) else { return Err(l("ui.069447006067")) };
            let key = node_b64_decode(&secret?);
            use hmac::Mac as _;
            let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(&key).unwrap();
            mac.update(format!("owner-link:{phone_fp}:{ticket}").as_bytes());
            let expected = mac.finalize().into_bytes();
            let a = js_string(&auth);
            let ok = a.len() == 64 && a.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)) && {
                use subtle::ConstantTimeEq as _;
                bool::from(node_hex_decode(&a).ct_eq(&expected))
            };
            if !ok {
                return Err(l("ui.a7c5eeefd965"));
            }
        } else if !sync.same_model(owner.get("name").unwrap_or(&Value::Null)) {
            return Err(l("ui.50ba70eff17a"));
        }
    }
    let qr = sync.bootstrap(owner.get("installId").cloned().unwrap_or(Value::Null)).await?;
    let encrypted = seal(&qr, &s.key, &format!("{identity}:confirm:{ticket}"))?;
    let mut body = Map::new();
    if let Some(t) = owner.get("ticket") {
        body.insert("ticket".into(), t.clone());
    }
    for (k, v) in encrypted.as_object().unwrap() {
        body.insert(k.clone(), v.clone());
    }
    let result = request(&phone_host, "/owner/confirm", Some(&Value::Object(body)), Some(phone)).await?;
    if result.is_null() {
        return Err(null_read("ok"));
    }
    if falsy(result.get("ok").unwrap_or(&Value::Null)) {
        return Err(l("ui.7056941737a9"));
    }
    let mut out = Map::new();
    out.insert("ok".into(), json!(true));
    if let Some(n) = phone.get("name") {
        out.insert("name".into(), n.clone());
    }
    Ok(Value::Object(out))
}

/// Contract-test stand-in for the LanSync object (fields given as JSON).
pub struct TestSync {
    v: Value,
    joining: std::sync::atomic::AtomicBool,
}
impl TestSync {
    pub fn from_json(v: &Value) -> Self {
        TestSync { v: v.clone(), joining: std::sync::atomic::AtomicBool::new(v["ownerJoining"].as_bool().unwrap_or(false)) }
    }
}
impl OwnerSync for TestSync {
    fn owner_joining(&self) -> bool {
        self.joining.load(std::sync::atomic::Ordering::SeqCst)
    }
    fn set_owner_joining(&self, v: bool) {
        self.joining.store(v, std::sync::atomic::Ordering::SeqCst)
    }
    fn start(&self) -> BoxFut<'_, R<()>> {
        Box::pin(async move { Ok(()) })
    }
    fn host(&self) -> String {
        self.v["host"].as_str().unwrap_or("").into()
    }
    fn fingerprint(&self) -> Value {
        self.v["fingerprint"].clone()
    }
    fn port(&self) -> Value {
        self.v["port"].clone()
    }
    fn name(&self) -> Value {
        self.v["name"].clone()
    }
    fn android_owns_connections(&self) -> bool {
        self.v["devices"].as_array().is_some_and(|a| !a.is_empty())
    }
    fn device_secret(&self, id: &Value) -> Option<R<String>> {
        let d = self.v["devices"].as_array()?.iter().find(|d| d.get("id") == Some(id))?;
        Some(Ok(d["secret"].as_str().unwrap_or("").into()))
    }
    fn same_model(&self, name: &Value) -> bool {
        self.v["sameModel"].as_array().is_some_and(|a| a.contains(name))
    }
    fn bootstrap(&self, expected: Value) -> BoxFut<'_, R<Value>> {
        let mut qr = self.v["qr"].clone();
        if let Value::Object(m) = &mut qr {
            m.insert("expectedInstallId".into(), expected);
        }
        Box::pin(async move { Ok(qr) })
    }
}
