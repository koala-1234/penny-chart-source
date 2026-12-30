//! Shared helpers of the `sync` batch (lan-sync / transfer / watch-sync). No JS file of its own; it holds what the
//! JS got from npm packages and Node built-ins:
//! - `qr_data_url(text, ecl, margin, width)`: `require('qrcode').toDataURL(text, {errorCorrectionLevel, margin, width})`.
//!   A line-by-line port of node-qrcode 1.5.4 (optimal segmentation with its Dijkstra and tie order, version choice,
//!   Reed-Solomon, mask penalty), so the module matrix and every pixel are the same. The PNG container is written by
//!   the `png` crate, so the base64 bytes differ from pngjs (different deflate); the decoded RGBA pixels are equal
//!   (contract test decodes both).
//! - `generate_cert(now)`: `require('selfsigned').generate([{name:'commonName',value:'Penny Chart LAN'}],
//!   {keySize:2048,algorithm:'sha256',days:3650})` of selfsigned 5.5.0 (@peculiar/x509). Same DER layout byte for byte
//!   (v3, 9-byte positive serial, CN as PrintableString, 1 year validity: selfsigned 5 ignores `days`, extensions
//!   basicConstraints/keyUsage/extKeyUsage/subjectAltName in that order, sha256WithRSAEncryption), same PEM text
//!   (cert: `\n` lines, no final newline; key: PKCS#8 `-----BEGIN PRIVATE KEY-----` with a final newline).
//!   notAfter = notBefore + 365 * 24 h (JS `setDate(+365)` in local time: equal in zones without DST, e.g. KST).
//! - `tls_server_config(cert_pem, key_pem)`: what `https.createServer({key, cert, minVersion:'TLSv1.2'})` needs; reads
//!   PKCS#8, PKCS#1 (old node-forge certificates) and SEC1 keys, `\n` or `\r\n` PEM.
//! - `serve(...)`: the HTTPS server (`https.createServer` + `headersTimeout` 10 s, `requestTimeout` 30 s,
//!   `maxConnections` 16, keep-alive 5 s). Responses are written exactly as Node 24 writes `res.writeHead(code,
//!   {Content-Type, Cache-Control, X-Content-Type-Options}); res.end(json)`: same header order, `Date`,
//!   `Connection: keep-alive` + `Keep-Alive: timeout=5` (or `Connection: close`), `Transfer-Encoding: chunked` with one chunk.
//! - `network_interfaces()` / `hostname()`: `os.networkInterfaces()` (IPv4 only, libuv's adapter filter) and `os.hostname()`.
//! - `is_private(ip)`, `private_network_addresses()`: lan-sync helpers that only need the interface list.
//! - `Secure`: `safeStorage` (DPAPI via `ui_common`), or a fake for the contract test.
//! - `execute_js(ctx, win, code)`: `webContents.executeJavaScript(code)` through the host's `win.eval`.
//! - `main_window(ctx)` / `is_main_window(ctx, win)`: the window showing `renderer/index.html`.
//! - `random_uuid()`: `crypto.randomUUID()` from `sec_common::random_bytes` (so the test can inject it).
//!
//! Test channel `__test:sync` (only with env `PENNY_S10_TEST=1` and no app) exposes these, watch-sync and test
//! instances of LanSync to `rust-host/tests/contract-s10-sync.cjs`.
#![allow(dead_code)]
use crate::ipc::{Ctx, Router};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub type BoxFut<T> = Pin<Box<dyn Future<Output = T> + Send + 'static>>;

pub fn test_mode() -> bool {
    crate::mods::dev_control::ENABLED && std::env::var("PENNY_S10_TEST").as_deref() == Ok("1")
}

// ====================================================================== random / uuid

/// `crypto.randomUUID()` (version 4) from the injectable random source.
pub fn random_uuid() -> String {
    let mut b = super::sec_common::random_bytes(16);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h = super::sec_common::hex(&b);
    format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
}

/// `buf.toString('base64url')`
pub fn b64url(b: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b)
}

pub fn sha256_hex(b: &[u8]) -> String {
    use sha2::Digest as _;
    super::sec_common::hex(&sha2::Sha256::digest(b))
}

// ====================================================================== safeStorage

pub trait Secure: Send + Sync {
    fn available(&self) -> bool;
    fn encrypt(&self, s: &str) -> Result<Vec<u8>, String>;
    fn decrypt(&self, b: &[u8]) -> Result<String, String>;
}

/// Electron `safeStorage` as the Rust host provides it (DPAPI, `ui_common`).
pub struct Dpapi;
impl Secure for Dpapi {
    fn available(&self) -> bool {
        super::ui_common::encryption_available()
    }
    fn encrypt(&self, s: &str) -> Result<Vec<u8>, String> {
        super::ui_common::encrypt_string(s)
    }
    fn decrypt(&self, b: &[u8]) -> Result<String, String> {
        super::ui_common::decrypt_string(b)
    }
}

/// Contract-test stand-in, identical to the JS one in contract-s10-sync.cjs (`fake:` + text).
pub struct FakeSecure;
impl Secure for FakeSecure {
    fn available(&self) -> bool {
        true
    }
    fn encrypt(&self, s: &str) -> Result<Vec<u8>, String> {
        Ok(format!("fake:{s}").into_bytes())
    }
    fn decrypt(&self, b: &[u8]) -> Result<String, String> {
        let s = String::from_utf8_lossy(b);
        s.strip_prefix("fake:").map(str::to_string).ok_or_else(|| "fake decrypt failed".to_string())
    }
}

/// The app's safeStorage; the fake only in the headless harness with `PENNY_SYNC_FAKE_SECURE=1`.
pub fn app_secure(ctx: &Ctx) -> Arc<dyn Secure> {
    if ctx.app.is_none() && test_mode() && std::env::var("PENNY_SYNC_FAKE_SECURE").as_deref() == Ok("1") {
        Arc::new(FakeSecure)
    } else {
        Arc::new(Dpapi)
    }
}

// ====================================================================== windows / renderer

fn window_url(ctx: &Ctx, win: u64) -> Option<String> {
    use tauri::Manager as _;
    let app = ctx.app.as_ref()?;
    let w = app.get_webview_window(&crate::wins::label(win))?;
    w.url().ok().map(|u| u.to_string())
}

/// JS `guard`: `/^file:/` and `endsWith('/renderer/index.html')`. The Tauri page URL is not `file:` (custom
/// protocol), so only the path is checked. Headless harness: window 1 is the main window.
pub fn is_main_window(ctx: &Ctx, win: u64) -> bool {
    match &ctx.app {
        None => win == 1,
        Some(_) => window_url(ctx, win).is_some_and(|u| is_main_page(&u)),
    }
}

/// The app page: `/renderer/index.html` when the source root is served (sidecar and dev builds), `/index.html` when the
/// packaged renderer folder is the asset root (Node-free install). Query and fragment are ignored.
pub fn is_main_page(url: &str) -> bool {
    let u = url.split(['?', '#']).next().unwrap_or("");
    let path = u.find("://").map(|i| &u[i + 3..]).map(|r| r.find('/').map(|j| &r[j..]).unwrap_or("/")).unwrap_or(u);
    path == "/index.html" || path.ends_with("/renderer/index.html")
}

/// `BrowserWindow.getAllWindows().find(w => /renderer[\\/]index.html/.test(url))`
pub fn main_window(ctx: &Ctx) -> Option<u64> {
    let app = ctx.app.as_ref()?;
    use tauri::Manager as _;
    let wins = app.webview_windows();
    let mut ids: Vec<(u64, String)> = wins.iter().map(|(l, w)| (crate::wins::win_id(l), w.url().map(|u| u.to_string()).unwrap_or_default())).collect();
    ids.sort();
    ids.into_iter().find(|(_, u)| is_main_page(u)).map(|(id, _)| id)
}

/// `webContents.executeJavaScript(code)` in window `win`; the value comes back JSON-decoded (codec tags unwrapped).
pub async fn execute_js(ctx: &Ctx, win: u64, code: &str) -> Result<Value, String> {
    let app = ctx.app.as_ref().ok_or("no window")?;
    let host = crate::host::host(app).ok_or("no host")?;
    let r = crate::wins::eval(&host, &json!({"win": win, "code": code})).await.map_err(|e| e.get("message").and_then(Value::as_str).unwrap_or("eval failed").to_string())?;
    let text = r.as_str().unwrap_or("null");
    let v: Value = serde_json::from_str(text).unwrap_or(Value::Null);
    Ok(crate::ipc::unwrap(v))
}

// ====================================================================== os

/// `os.hostname()` (libuv `GetHostNameW` = the DNS host name).
pub fn hostname() -> String {
    #[cfg(windows)]
    {
        use windows::Win32::System::SystemInformation::{ComputerNameDnsHostname, GetComputerNameExW};
        let mut n: u32 = 0;
        unsafe {
            let _ = GetComputerNameExW(ComputerNameDnsHostname, None, &mut n);
        }
        let mut buf = vec![0u16; n as usize + 1];
        let mut len = buf.len() as u32;
        if unsafe { GetComputerNameExW(ComputerNameDnsHostname, Some(windows::core::PWSTR(buf.as_mut_ptr())), &mut len) }.is_ok() {
            return String::from_utf16_lossy(&buf[..len as usize]);
        }
    }
    std::env::var("COMPUTERNAME").unwrap_or_default()
}

#[derive(Clone, Debug)]
pub struct NetIf {
    pub name: String,
    pub address: String,
    pub internal: bool,
}

/// `os.networkInterfaces()` flattened, IPv4 entries only (libuv: adapters that are up and have a unicast address;
/// name = FriendlyName; internal = software loopback). Order: adapter order, then address order.
pub fn network_interfaces() -> Vec<NetIf> {
    let mut out = Vec::new();
    #[cfg(windows)]
    unsafe {
        use windows::Win32::NetworkManagement::IpHelper::*;
        use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
        use windows::Win32::Networking::WinSock::{AF_INET, AF_UNSPEC, SOCKADDR_IN};
        let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
        let mut size: u32 = 15000;
        let mut buf: Vec<u64> = Vec::new();
        for _ in 0..4 {
            buf = vec![0u64; size as usize / 8 + 1];
            let r = GetAdaptersAddresses(AF_UNSPEC.0 as u32, flags, None, Some(buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH), &mut size);
            if r == 0 {
                break;
            }
            if r != 111 {
                // ERROR_BUFFER_OVERFLOW = 111; anything else: no list
                return out;
            }
        }
        let mut a = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
        while !a.is_null() {
            let ad = &*a;
            if ad.OperStatus == IfOperStatusUp && !ad.FirstUnicastAddress.is_null() {
                let name = ad.FriendlyName.to_string().unwrap_or_default();
                let internal = ad.IfType == 24; // IF_TYPE_SOFTWARE_LOOPBACK
                let mut u = ad.FirstUnicastAddress;
                while !u.is_null() {
                    let sa = (*u).Address.lpSockaddr;
                    if !sa.is_null() && (*sa).sa_family == AF_INET {
                        let sin = &*(sa as *const SOCKADDR_IN);
                        let b = sin.sin_addr.S_un.S_addr.to_ne_bytes();
                        out.push(NetIf { name: name.clone(), address: format!("{}.{}.{}.{}", b[0], b[1], b[2], b[3]), internal });
                    }
                    u = (*u).Next;
                }
            }
            a = ad.Next;
        }
    }
    out
}

/// lan-sync `isPrivate(ip)`
pub fn is_private(ip: &str) -> bool {
    let ip = ip.strip_prefix("::ffff:").unwrap_or(ip);
    if ip == "::1" {
        return true;
    }
    let parts: Vec<&str> = ip.split('.').collect();
    if parts.len() != 4 || !parts.iter().all(|p| (1..=3).contains(&p.len()) && p.bytes().all(|c| c.is_ascii_digit())) {
        return false;
    }
    let p: Vec<u32> = parts.iter().map(|x| x.parse().unwrap()).collect();
    if p.iter().any(|n| *n > 255) {
        return false;
    }
    p[0] == 10 || p[0] == 127 || (p[0] == 192 && p[1] == 168) || (p[0] == 172 && (16..=31).contains(&p[1]))
}

/// lan-sync `privateNetworkAddresses()`
pub fn private_network_addresses() -> Vec<String> {
    let virt = regex::Regex::new(r"(?i)vethernet|wsl|hyper-v|docker|virtualbox|vmware|vpn|tailscale|zerotier|loopback|bluetooth").unwrap();
    let mut found: Vec<String> = network_interfaces()
        .into_iter()
        .filter(|i| !virt.is_match(&i.name) && !i.internal && !i.address.starts_with("169.254.") && !i.address.starts_with("127.") && is_private(&i.address))
        .map(|i| i.address)
        .collect();
    let rank = |ip: &str| if ip.starts_with("192.168.") { 0 } else if ip.starts_with("10.") { 1 } else { 2 };
    found.sort_by_key(|a| rank(a));
    found
}

/// `Object.values(os.networkInterfaces()).flat().filter(IPv4 && !internal && isPrivate)` (lan-sync status)
pub fn status_addresses() -> Vec<String> {
    // Node groups by name (object keyed by name, in first-seen order) before flattening
    let all = network_interfaces();
    let mut names: Vec<String> = Vec::new();
    for i in &all {
        if !names.contains(&i.name) {
            names.push(i.name.clone());
        }
    }
    let mut out = Vec::new();
    for n in names {
        for i in all.iter().filter(|i| i.name == n) {
            if !i.internal && is_private(&i.address) {
                out.push(i.address.clone());
            }
        }
    }
    out
}

/// `os.tmpdir()`
pub fn tmpdir() -> std::path::PathBuf {
    let p = std::env::temp_dir();
    let s = p.to_string_lossy();
    let t = s.trim_end_matches('\\');
    std::path::PathBuf::from(if t.len() < s.len() && !t.ends_with(':') { t.to_string() } else { s.to_string() })
}

// ====================================================================== QR (node-qrcode 1.5.4)

pub mod qr {
    #[derive(Clone, Copy, PartialEq, Debug)]
    pub enum Mode {
        Num,
        Alnum,
        Byte,
    }
    impl Mode {
        fn bit(self) -> u32 {
            match self {
                Mode::Num => 1,
                Mode::Alnum => 2,
                Mode::Byte => 4,
            }
        }
        fn cc(self, v: usize) -> usize {
            let t = match self {
                Mode::Num => [10, 12, 14],
                Mode::Alnum => [9, 11, 13],
                Mode::Byte => [8, 16, 16],
            };
            if v < 10 {
                t[0]
            } else if v < 27 {
                t[1]
            } else {
                t[2]
            }
        }
        fn bits(self, len: usize) -> usize {
            match self {
                Mode::Num => 10 * (len / 3) + if len % 3 > 0 { (len % 3) * 3 + 1 } else { 0 },
                Mode::Alnum => 11 * (len / 2) + 6 * (len % 2),
                Mode::Byte => len * 8,
            }
        }
    }
    const ALNUM: &str = "0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ $%*+-./:";
    fn class(c: char) -> Mode {
        if c.is_ascii_digit() {
            Mode::Num
        } else if ALNUM.contains(c) {
            Mode::Alnum
        } else {
            Mode::Byte
        }
    }

    #[derive(Clone, Debug)]
    struct Seg {
        mode: Mode,
        data: String,
    }
    impl Seg {
        fn len(&self) -> usize {
            match self.mode {
                Mode::Byte => self.data.len(),
                _ => self.data.chars().count(),
            }
        }
        fn bits(&self) -> usize {
            self.mode.bits(self.len())
        }
    }

    /// `getSegmentsFromString` (kanji off): maximal runs of digits / alphanumeric non-digits / everything else.
    fn raw_split(s: &str) -> Vec<Seg> {
        let mut out: Vec<Seg> = Vec::new();
        for c in s.chars() {
            let m = class(c);
            match out.last_mut() {
                Some(l) if l.mode == m => l.data.push(c),
                _ => out.push(Seg { mode: m, data: c.to_string() }),
            }
        }
        out
    }

    const EC_BLOCKS: [usize; 160] = [
        1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 2, 2, 1, 2, 2, 4, 1, 2, 4, 4, 2, 4, 4, 4, 2, 4, 6, 5, 2, 4, 6, 6, 2, 5, 8, 8, 4, 5, 8, 8, 4, 5, 8, 11, 4, 8, 10, 11, 4, 9, 12, 16, 4, 9, 16,
        16, 6, 10, 12, 18, 6, 10, 17, 16, 6, 11, 16, 19, 6, 13, 18, 21, 7, 14, 21, 25, 8, 16, 20, 25, 8, 17, 23, 25, 9, 17, 23, 34, 9, 18, 25, 30, 10, 20, 27, 32, 12, 21, 29,
        35, 12, 23, 34, 37, 12, 25, 34, 40, 13, 26, 35, 42, 14, 28, 38, 45, 15, 29, 40, 48, 16, 31, 43, 51, 17, 33, 45, 54, 18, 35, 48, 57, 19, 37, 51, 60, 19, 38, 53, 63, 20,
        40, 56, 66, 21, 43, 59, 70, 22, 45, 62, 74, 24, 47, 65, 77, 25, 49, 68, 81,
    ];
    const EC_CODEWORDS: [usize; 160] = [
        7, 10, 13, 17, 10, 16, 22, 28, 15, 26, 36, 44, 20, 36, 52, 64, 26, 48, 72, 88, 36, 64, 96, 112, 40, 72, 108, 130, 48, 88, 132, 156, 60, 110, 160, 192, 72, 130, 192, 224,
        80, 150, 224, 264, 96, 176, 260, 308, 104, 198, 288, 352, 120, 216, 320, 384, 132, 240, 360, 432, 144, 280, 408, 480, 168, 308, 448, 532, 180, 338, 504, 588, 196, 364,
        546, 650, 224, 416, 600, 700, 224, 442, 644, 750, 252, 476, 690, 816, 270, 504, 750, 900, 300, 560, 810, 960, 312, 588, 870, 1050, 336, 644, 952, 1110, 360, 700, 1020,
        1200, 390, 728, 1050, 1260, 420, 784, 1140, 1350, 450, 812, 1200, 1440, 480, 868, 1290, 1530, 510, 924, 1350, 1620, 540, 980, 1440, 1710, 570, 1036, 1530, 1800, 570,
        1064, 1590, 1890, 600, 1120, 1680, 1980, 630, 1204, 1770, 2100, 660, 1260, 1860, 2220, 720, 1316, 1950, 2310, 750, 1372, 2040, 2430,
    ];
    const CODEWORDS: [usize; 41] = [
        0, 26, 44, 70, 100, 134, 172, 196, 242, 292, 346, 404, 466, 532, 581, 655, 733, 815, 901, 991, 1085, 1156, 1258, 1364, 1474, 1588, 1706, 1828, 1921, 2051, 2185, 2323,
        2465, 2611, 2761, 2876, 3034, 3196, 3362, 3532, 3706,
    ];

    /// EC level: L=bit 1, M=0, Q=3, H=2; table column L,M,Q,H
    #[derive(Clone, Copy)]
    pub struct Ecl {
        bit: u32,
        col: usize,
    }
    pub fn ecl(s: &str) -> Ecl {
        match s.to_ascii_lowercase().as_str() {
            "l" | "low" => Ecl { bit: 1, col: 0 },
            "q" | "quartile" => Ecl { bit: 3, col: 2 },
            "h" | "high" => Ecl { bit: 2, col: 3 },
            _ => Ecl { bit: 0, col: 1 },
        }
    }
    fn ec_total(v: usize, e: Ecl) -> usize {
        EC_CODEWORDS[(v - 1) * 4 + e.col]
    }
    fn ec_blocks(v: usize, e: Ecl) -> usize {
        EC_BLOCKS[(v - 1) * 4 + e.col]
    }
    fn data_bits(v: usize, e: Ecl) -> usize {
        (CODEWORDS[v] - ec_total(v, e)) * 8
    }
    fn capacity(v: usize, e: Ecl, m: Mode) -> usize {
        let usable = data_bits(v, e) as f64 - (m.cc(v) + 4) as f64;
        (match m {
            Mode::Num => (usable / 10.0) * 3.0,
            Mode::Alnum => (usable / 11.0) * 2.0,
            Mode::Byte => usable / 8.0,
        })
        .floor()
        .max(f64::MIN) as isize as usize
    }
    fn best_version(segs: &[Seg], e: Ecl) -> Option<usize> {
        if segs.is_empty() {
            return Some(1);
        }
        if segs.len() > 1 {
            return (1..=40).find(|&v| segs.iter().map(|s| s.mode.cc(v) + 4 + s.bits()).sum::<usize>() <= data_bits(v, e));
        }
        let s = &segs[0];
        (1..=40).find(|&v| {
            let c = data_bits(v, e) as isize - (s.mode.cc(v) + 4) as isize;
            c >= 0 && s.len() <= capacity(v, e, s.mode)
        })
    }

    struct Node {
        data: String,
        mode: Mode,
        length: usize,
    }

    /// `Segments.fromString(data, version)`: Dijkstra over the per-run mode choices, exactly like node-qrcode.
    fn from_string(s: &str, version: usize) -> Vec<Seg> {
        let segs = raw_split(s);
        let mut nodes: Vec<Vec<Node>> = Vec::new();
        for g in &segs {
            let n = g.data.chars().count();
            nodes.push(match g.mode {
                Mode::Num => vec![
                    Node { data: g.data.clone(), mode: Mode::Num, length: n },
                    Node { data: g.data.clone(), mode: Mode::Alnum, length: n },
                    Node { data: g.data.clone(), mode: Mode::Byte, length: n },
                ],
                Mode::Alnum => vec![Node { data: g.data.clone(), mode: Mode::Alnum, length: n }, Node { data: g.data.clone(), mode: Mode::Byte, length: n }],
                Mode::Byte => vec![Node { data: g.data.clone(), mode: Mode::Byte, length: g.data.len() }],
            });
        }
        // graph: id 0 = start, 1 = end, 2 + k = node (i, j) in order
        let mut ids: Vec<(usize, usize)> = Vec::new();
        let mut id_of: std::collections::HashMap<(usize, usize), usize> = std::collections::HashMap::new();
        for (i, g) in nodes.iter().enumerate() {
            for j in 0..g.len() {
                id_of.insert((i, j), ids.len() + 2);
                ids.push((i, j));
            }
        }
        let total = ids.len() + 2;
        let mut adj: Vec<Vec<(usize, i64)>> = vec![Vec::new(); total];
        let mut last: Vec<usize> = vec![0; total];
        let mut prev: Vec<usize> = vec![0];
        for (i, g) in nodes.iter().enumerate() {
            let mut cur = Vec::new();
            for (j, node) in g.iter().enumerate() {
                let key = id_of[&(i, j)];
                cur.push(key);
                last[key] = 0;
                for &p in &prev {
                    let w;
                    if p != 0 && {
                        let (pi, pj) = ids[p - 2];
                        nodes[pi][pj].mode == node.mode
                    } {
                        w = node.mode.bits(last[p] + node.length) as i64 - node.mode.bits(last[p]) as i64;
                        last[p] += node.length;
                    } else {
                        if p != 0 {
                            last[p] = node.length;
                        }
                        w = (node.mode.bits(node.length) + 4 + node.mode.cc(version)) as i64;
                    }
                    adj[p].push((key, w));
                }
            }
            prev = cur;
        }
        for &p in &prev {
            adj[p].push((1, 0));
        }
        // dijkstrajs: array queue, stable sort by cost, shift; strict '>' relaxation
        let mut cost: Vec<Option<i64>> = vec![None; total];
        let mut pred: Vec<Option<usize>> = vec![None; total];
        cost[0] = Some(0);
        let mut queue: Vec<(usize, i64)> = vec![(0, 0)];
        while !queue.is_empty() {
            let (u, cu) = queue.remove(0);
            for &(v, w) in &adj[u] {
                let c = cu + w;
                if cost[v].is_none_or(|x| x > c) {
                    cost[v] = Some(c);
                    queue.push((v, c));
                    queue.sort_by_key(|q| q.1);
                    pred[v] = Some(u);
                }
            }
        }
        let mut path = vec![1usize];
        let mut u = 1usize;
        while let Some(p) = pred[u] {
            path.push(p);
            u = p;
        }
        path.reverse();
        let mut out: Vec<Seg> = Vec::new();
        for &k in &path[1..path.len() - 1] {
            let (i, j) = ids[k - 2];
            let n = &nodes[i][j];
            match out.last_mut() {
                Some(l) if l.mode == n.mode => l.data.push_str(&n.data),
                _ => out.push(Seg { mode: n.mode, data: n.data.clone() }),
            }
        }
        out.retain(|s| !s.data.is_empty());
        out
    }

    struct Bits {
        buf: Vec<u8>,
        len: usize,
    }
    impl Bits {
        fn put(&mut self, num: u32, n: usize) {
            for i in 0..n {
                self.bit((num >> (n - i - 1)) & 1 == 1);
            }
        }
        fn bit(&mut self, b: bool) {
            let i = self.len / 8;
            if self.buf.len() <= i {
                self.buf.push(0);
            }
            if b {
                self.buf[i] |= 0x80 >> (self.len % 8);
            }
            self.len += 1;
        }
    }

    fn gf() -> ([u8; 512], [u8; 256]) {
        let (mut exp, mut log) = ([0u8; 512], [0u8; 256]);
        let mut x: u32 = 1;
        for i in 0..255 {
            exp[i] = x as u8;
            log[x as usize] = i as u8;
            x <<= 1;
            if x & 0x100 != 0 {
                x ^= 0x11D;
            }
        }
        for i in 255..512 {
            exp[i] = exp[i - 255];
        }
        (exp, log)
    }
    fn gmul(t: &([u8; 512], [u8; 256]), x: u8, y: u8) -> u8 {
        if x == 0 || y == 0 {
            0
        } else {
            t.0[t.1[x as usize] as usize + t.1[y as usize] as usize]
        }
    }
    fn rs_encode(t: &([u8; 512], [u8; 256]), data: &[u8], degree: usize) -> Vec<u8> {
        let mut gen = vec![1u8];
        for i in 0..degree {
            let p2 = [1u8, t.0[i]];
            let mut c = vec![0u8; gen.len() + 1];
            for (a, &x) in gen.iter().enumerate() {
                for (b, &y) in p2.iter().enumerate() {
                    c[a + b] ^= gmul(t, x, y);
                }
            }
            gen = c;
        }
        let mut r: Vec<u8> = data.to_vec();
        r.extend(std::iter::repeat_n(0, degree));
        while r.len() as isize - gen.len() as isize >= 0 {
            let coeff = r[0];
            for i in 0..gen.len() {
                r[i] ^= gmul(t, gen[i], coeff);
            }
            let off = r.iter().position(|&x| x != 0).unwrap_or(r.len());
            r = r[off..].to_vec();
        }
        if degree > r.len() {
            let mut b = vec![0u8; degree - r.len()];
            b.extend(r);
            return b;
        }
        r
    }

    fn create_data(v: usize, e: Ecl, segs: &[Seg]) -> Vec<u8> {
        let mut b = Bits { buf: Vec::new(), len: 0 };
        for s in segs {
            b.put(s.mode.bit(), 4);
            b.put(s.len() as u32, s.mode.cc(v));
            match s.mode {
                Mode::Num => {
                    let d: Vec<u32> = s.data.chars().map(|c| c.to_digit(10).unwrap()).collect();
                    let mut i = 0;
                    while i + 3 <= d.len() {
                        b.put(d[i] * 100 + d[i + 1] * 10 + d[i + 2], 10);
                        i += 3;
                    }
                    let r = d.len() - i;
                    if r > 0 {
                        b.put(d[i..].iter().fold(0, |a, x| a * 10 + x), r * 3 + 1);
                    }
                }
                Mode::Alnum => {
                    let idx: Vec<u32> = s.data.chars().map(|c| ALNUM.find(c).unwrap() as u32).collect();
                    let mut i = 0;
                    while i + 2 <= idx.len() {
                        b.put(idx[i] * 45 + idx[i + 1], 11);
                        i += 2;
                    }
                    if idx.len() % 2 == 1 {
                        b.put(idx[i], 6);
                    }
                }
                Mode::Byte => {
                    for &x in s.data.as_bytes() {
                        b.put(x as u32, 8);
                    }
                }
            }
        }
        let total = CODEWORDS[v];
        let dbits = (total - ec_total(v, e)) * 8;
        if b.len + 4 <= dbits {
            b.put(0, 4);
        }
        while b.len % 8 != 0 {
            b.bit(false);
        }
        let rem = (dbits - b.len) / 8;
        for i in 0..rem {
            b.put(if i % 2 == 1 { 0x11 } else { 0xEC }, 8);
        }
        // codewords
        let data_total = total - ec_total(v, e);
        let blocks = ec_blocks(v, e);
        let g2 = total % blocks;
        let g1 = blocks - g2;
        let tot_g1 = total / blocks;
        let dc_g1 = data_total / blocks;
        let dc_g2 = dc_g1 + 1;
        let ec_count = tot_g1 - dc_g1;
        let t = gf();
        let mut off = 0;
        let (mut dc, mut ec) = (Vec::new(), Vec::new());
        let mut maxd = 0;
        for bi in 0..blocks {
            let size = if bi < g1 { dc_g1 } else { dc_g2 };
            let chunk: Vec<u8> = (off..off + size).map(|k| b.buf.get(k).copied().unwrap_or(0)).collect();
            ec.push(rs_encode(&t, &chunk, ec_count));
            dc.push(chunk);
            off += size;
            maxd = maxd.max(size);
        }
        let mut out = vec![0u8; total];
        let mut k = 0;
        for i in 0..maxd {
            for d in &dc {
                if i < d.len() {
                    out[k] = d[i];
                    k += 1;
                }
            }
        }
        for i in 0..ec_count {
            for r in &ec {
                out[k] = r[i];
                k += 1;
            }
        }
        out
    }

    pub struct Matrix {
        pub size: usize,
        pub data: Vec<u8>,
        res: Vec<bool>,
    }
    impl Matrix {
        fn set(&mut self, r: usize, c: usize, v: bool, reserved: bool) {
            let i = r * self.size + c;
            self.data[i] = v as u8;
            if reserved {
                self.res[i] = true;
            }
        }
        fn get(&self, r: usize, c: usize) -> u8 {
            self.data[r * self.size + c]
        }
    }

    fn bch_digit(mut d: u32) -> i32 {
        let mut n = 0;
        while d != 0 {
            n += 1;
            d >>= 1;
        }
        n
    }
    fn format_bits(e: Ecl, mask: u32) -> u32 {
        const G15: u32 = (1 << 10) | (1 << 8) | (1 << 5) | (1 << 4) | (1 << 2) | (1 << 1) | 1;
        const G15_MASK: u32 = (1 << 14) | (1 << 12) | (1 << 10) | (1 << 4) | (1 << 1);
        let data = (e.bit << 3) | mask;
        let mut d = data << 10;
        while bch_digit(d) - bch_digit(G15) >= 0 {
            d ^= G15 << (bch_digit(d) - bch_digit(G15));
        }
        ((data << 10) | d) ^ G15_MASK
    }
    fn version_bits(v: u32) -> u32 {
        const G18: u32 = (1 << 12) | (1 << 11) | (1 << 10) | (1 << 9) | (1 << 8) | (1 << 5) | (1 << 2) | 1;
        let mut d = v << 12;
        while bch_digit(d) - bch_digit(G18) >= 0 {
            d ^= G18 << (bch_digit(d) - bch_digit(G18));
        }
        (v << 12) | d
    }
    fn setup_format(m: &mut Matrix, e: Ecl, mask: u32) {
        let size = m.size;
        let bits = format_bits(e, mask);
        for i in 0..15 {
            let md = (bits >> i) & 1 == 1;
            if i < 6 {
                m.set(i, 8, md, true);
            } else if i < 8 {
                m.set(i + 1, 8, md, true);
            } else {
                m.set(size - 15 + i, 8, md, true);
            }
            if i < 8 {
                m.set(8, size - i - 1, md, true);
            } else if i < 9 {
                m.set(8, 15 - i - 1 + 1, md, true);
            } else {
                m.set(8, 15 - i - 1, md, true);
            }
        }
        m.set(size - 8, 8, true, true);
    }
    fn align_coords(v: usize) -> Vec<usize> {
        if v == 1 {
            return vec![];
        }
        let count = v / 7 + 2;
        let size = v * 4 + 17;
        let iv = if size == 145 { 26 } else { (((size - 13) as f64) / ((2 * count - 2) as f64)).ceil() as usize * 2 };
        let mut pos = vec![size - 7];
        for i in 1..count - 1 {
            let p = pos[i - 1] - iv;
            pos.push(p);
        }
        pos.push(6);
        pos.reverse();
        pos
    }
    fn mask_at(p: u32, i: usize, j: usize) -> bool {
        match p {
            0 => (i + j) % 2 == 0,
            1 => i % 2 == 0,
            2 => j % 3 == 0,
            3 => (i + j) % 3 == 0,
            4 => (i / 2 + j / 3) % 2 == 0,
            5 => (i * j) % 2 + (i * j) % 3 == 0,
            6 => ((i * j) % 2 + (i * j) % 3) % 2 == 0,
            _ => ((i * j) % 3 + (i + j) % 2) % 2 == 0,
        }
    }
    fn apply_mask(p: u32, m: &mut Matrix) {
        let size = m.size;
        for col in 0..size {
            for row in 0..size {
                if m.res[row * size + col] {
                    continue;
                }
                m.data[row * size + col] ^= mask_at(p, row, col) as u8;
            }
        }
    }
    fn penalty(m: &Matrix) -> u64 {
        let size = m.size;
        let mut pts: u64 = 0;
        // N1
        for row in 0..size {
            let (mut sc, mut sr) = (0u64, 0u64);
            let (mut lc, mut lr): (Option<u8>, Option<u8>) = (None, None);
            for col in 0..size {
                let a = m.get(row, col);
                if Some(a) == lc {
                    sc += 1;
                } else {
                    if sc >= 5 {
                        pts += 3 + (sc - 5);
                    }
                    lc = Some(a);
                    sc = 1;
                }
                let b = m.get(col, row);
                if Some(b) == lr {
                    sr += 1;
                } else {
                    if sr >= 5 {
                        pts += 3 + (sr - 5);
                    }
                    lr = Some(b);
                    sr = 1;
                }
            }
            if sc >= 5 {
                pts += 3 + (sc - 5);
            }
            if sr >= 5 {
                pts += 3 + (sr - 5);
            }
        }
        // N2
        let mut n2 = 0;
        for row in 0..size - 1 {
            for col in 0..size - 1 {
                let s = m.get(row, col) + m.get(row, col + 1) + m.get(row + 1, col) + m.get(row + 1, col + 1);
                if s == 4 || s == 0 {
                    n2 += 1;
                }
            }
        }
        pts += n2 * 3;
        // N3
        let mut n3 = 0;
        for row in 0..size {
            let (mut bc, mut br) = (0u32, 0u32);
            for col in 0..size {
                bc = ((bc << 1) & 0x7FF) | m.get(row, col) as u32;
                if col >= 10 && (bc == 0x5D0 || bc == 0x05D) {
                    n3 += 1;
                }
                br = ((br << 1) & 0x7FF) | m.get(col, row) as u32;
                if col >= 10 && (br == 0x5D0 || br == 0x05D) {
                    n3 += 1;
                }
            }
        }
        pts += n3 * 40;
        // N4
        let dark: u64 = m.data.iter().map(|&x| x as u64).sum();
        let k = (((dark as f64 * 100.0 / m.data.len() as f64) / 5.0).ceil() - 10.0).abs();
        pts + k as u64 * 10
    }

    /// `QRCode.create(text, {errorCorrectionLevel})` -> module matrix.
    pub fn create(text: &str, e: Ecl) -> Result<Matrix, String> {
        if text.is_empty() {
            return Err("No input text".into());
        }
        let est = best_version(&raw_split(text), e);
        let segs = from_string(text, est.unwrap_or(40));
        let v = best_version(&segs, e).ok_or("The amount of data is too big to be stored in a QR Code")?;
        let data = create_data(v, e, &segs);
        let size = v * 4 + 17;
        let mut m = Matrix { size, data: vec![0; size * size], res: vec![false; size * size] };
        // finder
        for (row, col) in [(0usize, 0usize), (size - 7, 0), (0, size - 7)] {
            for r in -1i32..=7 {
                let rr = row as i32 + r;
                if rr <= -1 || size as i32 <= rr {
                    continue;
                }
                for c in -1i32..=7 {
                    let cc = col as i32 + c;
                    if cc <= -1 || size as i32 <= cc {
                        continue;
                    }
                    let dark = ((0..=6).contains(&r) && (c == 0 || c == 6)) || ((0..=6).contains(&c) && (r == 0 || r == 6)) || ((2..=4).contains(&r) && (2..=4).contains(&c));
                    m.set(rr as usize, cc as usize, dark, true);
                }
            }
        }
        // timing
        for r in 8..size - 8 {
            let val = r % 2 == 0;
            m.set(r, 6, val, true);
            m.set(6, r, val, true);
        }
        // alignment
        let pos = align_coords(v);
        let n = pos.len();
        for i in 0..n {
            for j in 0..n {
                if (i == 0 && j == 0) || (i == 0 && j == n - 1) || (i == n - 1 && j == 0) {
                    continue;
                }
                let (row, col) = (pos[i] as i32, pos[j] as i32);
                for r in -2i32..=2 {
                    for c in -2i32..=2 {
                        let dark = r == -2 || r == 2 || c == -2 || c == 2 || (r == 0 && c == 0);
                        m.set((row + r) as usize, (col + c) as usize, dark, true);
                    }
                }
            }
        }
        setup_format(&mut m, e, 0);
        if v >= 7 {
            let bits = version_bits(v as u32);
            for i in 0..18 {
                let row = i / 3;
                let col = i % 3 + size - 8 - 3;
                let md = (bits >> i) & 1 == 1;
                m.set(row, col, md, true);
                m.set(col, row, md, true);
            }
        }
        // data
        let mut inc: i32 = -1;
        let mut row: i32 = size as i32 - 1;
        let (mut bit, mut byte) = (7i32, 0usize);
        let mut col = size as i32 - 1;
        while col > 0 {
            if col == 6 {
                col -= 1;
            }
            loop {
                for c in 0..2 {
                    let cc = (col - c) as usize;
                    if !m.res[row as usize * size + cc] {
                        let dark = byte < data.len() && (data[byte] >> bit) & 1 == 1;
                        m.set(row as usize, cc, dark, false);
                        bit -= 1;
                        if bit == -1 {
                            byte += 1;
                            bit = 7;
                        }
                    }
                }
                row += inc;
                if row < 0 || size as i32 <= row {
                    row -= inc;
                    inc = -inc;
                    break;
                }
            }
            col -= 2;
        }
        // best mask
        let mut best = 0;
        let mut low = u64::MAX;
        for p in 0..8 {
            setup_format(&mut m, e, p);
            apply_mask(p, &mut m);
            let pen = penalty(&m);
            apply_mask(p, &mut m);
            if pen < low {
                low = pen;
                best = p;
            }
        }
        apply_mask(best, &mut m);
        setup_format(&mut m, e, best);
        Ok(m)
    }

    /// RGBA pixels of `toDataURL(text, {errorCorrectionLevel, margin, width})` (dark #000000ff, light #ffffffff).
    pub fn render(m: &Matrix, margin: usize, width: usize) -> (usize, Vec<u8>) {
        let size = m.size;
        let margin_f = margin as f64;
        let full = (size + margin * 2) as f64;
        let scale = if width >= 21 && width as f64 >= full { width as f64 / full } else { 4.0 };
        let sym = (full * scale).floor() as usize;
        let sm = margin_f * scale;
        let mut img = vec![0u8; sym * sym * 4];
        for i in 0..sym {
            for j in 0..sym {
                let (fi, fj) = (i as f64, j as f64);
                let mut dark = false;
                if fi >= sm && fj >= sm && fi < sym as f64 - sm && fj < sym as f64 - sm {
                    let is = ((fi - sm) / scale).floor() as usize;
                    let js = ((fj - sm) / scale).floor() as usize;
                    dark = m.data[is * size + js] != 0;
                }
                let c = if dark { [0, 0, 0, 255] } else { [255, 255, 255, 255] };
                img[(i * sym + j) * 4..(i * sym + j) * 4 + 4].copy_from_slice(&c);
            }
        }
        (sym, img)
    }
}

/// `QRCode.toDataURL(text, {errorCorrectionLevel, margin, width})`
pub fn qr_data_url(text: &str, ecl: &str, margin: usize, width: usize) -> Result<String, String> {
    let m = qr::create(text, qr::ecl(ecl))?;
    let (w, px) = qr::render(&m, margin, width);
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, w as u32, w as u32);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut wr = enc.write_header().map_err(|e| e.to_string())?;
        wr.write_image_data(&px).map_err(|e| e.to_string())?;
    }
    Ok(format!("data:image/png;base64,{}", super::sec_common::b64(&out)))
}

// ====================================================================== certificate (selfsigned 5.5.0)

struct OsRng;
impl rsa::rand_core::RngCore for OsRng {
    fn next_u32(&mut self) -> u32 {
        let mut b = [0u8; 4];
        self.fill_bytes(&mut b);
        u32::from_le_bytes(b)
    }
    fn next_u64(&mut self) -> u64 {
        let mut b = [0u8; 8];
        self.fill_bytes(&mut b);
        u64::from_le_bytes(b)
    }
    fn fill_bytes(&mut self, d: &mut [u8]) {
        getrandom::getrandom(d).expect("OS random");
    }
    fn try_fill_bytes(&mut self, d: &mut [u8]) -> Result<(), rsa::rand_core::Error> {
        self.fill_bytes(d);
        Ok(())
    }
}
impl rsa::rand_core::CryptoRng for OsRng {}

/// TEST SEAM (contract test): fixed key (PKCS#8 PEM), serial bytes and notBefore for the next `generate_cert`.
pub struct CertSeed {
    pub key_pem: String,
    pub serial: Vec<u8>,
    pub time: f64,
}
static CERT_SEED: Mutex<Option<CertSeed>> = Mutex::new(None);
pub fn set_cert_seed(s: Option<CertSeed>) {
    *CERT_SEED.lock().unwrap() = s;
}

fn der(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    let n = content.len();
    if n < 0x80 {
        out.push(n as u8);
    } else {
        let b: Vec<u8> = n.to_be_bytes().iter().copied().skip_while(|x| *x == 0).collect();
        out.push(0x80 | b.len() as u8);
        out.extend(b);
    }
    out.extend_from_slice(content);
    out
}
fn seq(parts: &[Vec<u8>]) -> Vec<u8> {
    der(0x30, &parts.concat())
}

fn civil(ms: f64) -> (i64, i64, i64, i64, i64, i64) {
    let secs = (ms / 1000.0).floor() as i64;
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    (y, m, d, rem / 3600, rem % 3600 / 60, rem % 60)
}

fn asn_time(ms: f64) -> Vec<u8> {
    let (y, mo, d, h, mi, s) = civil(ms);
    if (1950..2050).contains(&y) {
        der(0x17, format!("{:02}{mo:02}{d:02}{h:02}{mi:02}{s:02}Z", y % 100).as_bytes())
    } else {
        der(0x18, format!("{y:04}{mo:02}{d:02}{h:02}{mi:02}{s:02}Z").as_bytes())
    }
}

/// `new Date(ms).toUTCString()` (HTTP Date header)
pub fn http_date(ms: f64) -> String {
    let (y, mo, d, h, mi, s) = civil(ms);
    let days = (ms / 1000.0).floor() as i64 / 86400;
    let wd = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"][days.rem_euclid(7) as usize];
    let mn = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"][(mo - 1) as usize];
    format!("{wd}, {d:02} {mn} {y:04} {h:02}:{mi:02}:{s:02} GMT")
}

/// `new Date(ms).toISOString()`
pub fn iso(ms: f64) -> String {
    let (y, mo, d, h, mi, s) = civil(ms);
    let milli = (ms - (ms / 1000.0).floor() * 1000.0) as i64;
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}.{milli:03}Z")
}

fn pem_lines(label: &str, der: &[u8], final_newline: bool) -> String {
    let b = super::sec_common::b64(der);
    let lines: Vec<&str> = b.as_bytes().chunks(64).map(|c| std::str::from_utf8(c).unwrap()).collect();
    format!("-----BEGIN {label}-----\n{}\n-----END {label}-----{}", lines.join("\n"), if final_newline { "\n" } else { "" })
}

/// `selfsigned.generate(...)` -> (cert PEM, private key PEM)
pub fn generate_cert(now: f64) -> Result<(String, String), String> {
    use rsa::pkcs1::EncodeRsaPublicKey as _;
    use rsa::pkcs8::{DecodePrivateKey as _, EncodePrivateKey as _};
    use rsa::signature::{SignatureEncoding as _, Signer as _};
    let seed = CERT_SEED.lock().unwrap().take();
    let (key, serial, t) = match seed {
        Some(s) => (rsa::RsaPrivateKey::from_pkcs8_pem(&s.key_pem).map_err(|e| e.to_string())?, s.serial, s.time),
        None => {
            let mut serial = vec![0u8; 9];
            getrandom::getrandom(&mut serial).map_err(|e| e.to_string())?;
            (rsa::RsaPrivateKey::new(&mut OsRng, 2048).map_err(|e| e.to_string())?, serial, now)
        }
    };
    let mut serial = serial;
    // toPositiveHex: first hex digit >= 8 -> minus 8
    if serial[0] >= 0x80 {
        serial[0] -= 0x80;
    }
    let t = (t / 1000.0).floor() * 1000.0;
    const CN: &[u8] = b"Penny Chart LAN";
    let oid = |b: &[u8]| der(0x06, b);
    let sha256_rsa = seq(&[oid(&[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0b]), vec![0x05, 0x00]]);
    let name = seq(&[der(0x31, &seq(&[oid(&[0x55, 0x04, 0x03]), der(0x13, CN)]))]);
    let pub_der = key.to_public_key().to_pkcs1_der().map_err(|e| e.to_string())?;
    let mut bits = vec![0u8];
    bits.extend_from_slice(pub_der.as_bytes());
    let spki = seq(&[seq(&[oid(&[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01]), vec![0x05, 0x00]]), der(0x03, &bits)]);
    let critical = vec![0x01, 0x01, 0xff];
    let exts = seq(&[
        seq(&[oid(&[0x55, 0x1d, 0x13]), critical.clone(), der(0x04, &[0x30, 0x00])]),
        seq(&[oid(&[0x55, 0x1d, 0x0f]), critical, der(0x04, &[0x03, 0x02, 0x05, 0xa0])]),
        seq(&[
            oid(&[0x55, 0x1d, 0x25]),
            der(0x04, &seq(&[oid(&[0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x01]), oid(&[0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x02])])),
        ]),
        seq(&[oid(&[0x55, 0x1d, 0x11]), der(0x04, &seq(&[der(0x82, CN)]))]),
    ]);
    let tbs = seq(&[
        der(0xa0, &der(0x02, &[0x02])),
        der(0x02, &serial),
        sha256_rsa.clone(),
        name.clone(),
        seq(&[asn_time(t), asn_time(t + 365.0 * 86400000.0)]),
        name,
        spki,
        der(0xa3, &exts),
    ]);
    let signer = rsa::pkcs1v15::SigningKey::<sha2::Sha256>::new(key.clone());
    let sig = signer.sign(&tbs).to_vec();
    let mut sbits = vec![0u8];
    sbits.extend(sig);
    let cert = seq(&[tbs, sha256_rsa, der(0x03, &sbits)]);
    let pkcs8 = key.to_pkcs8_der().map_err(|e| e.to_string())?;
    Ok((pem_lines("CERTIFICATE", &cert, false), pem_lines("PRIVATE KEY", pkcs8.as_bytes(), true)))
}

/// First PEM block of `label` (any line endings) -> DER.
pub fn pem_der(pem: &str, label: &str) -> Option<Vec<u8>> {
    let begin = format!("-----BEGIN {label}-----");
    let end = format!("-----END {label}-----");
    let s = pem.find(&begin)? + begin.len();
    let e = s + pem[s..].find(&end)?;
    let body: String = pem[s..e].chars().filter(|c| !c.is_whitespace()).collect();
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.decode(body).ok()
}

/// `new crypto.X509Certificate(pem).raw` -> SHA-256 hex (the pinned fingerprint).
pub fn cert_fingerprint(cert_pem: &str) -> Result<String, String> {
    pem_der(cert_pem, "CERTIFICATE").map(|d| sha256_hex(&d)).ok_or_else(|| "error:0680007B:asn1 encoding routines::header too long".to_string())
}

pub fn tls_server_config(cert_pem: &str, key_pem: &str) -> Result<Arc<rustls::ServerConfig>, String> {
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs1KeyDer, PrivatePkcs8KeyDer, PrivateSec1KeyDer};
    let cert = pem_der(cert_pem, "CERTIFICATE").ok_or("Invalid certificate")?;
    let key: PrivateKeyDer<'static> = if let Some(d) = pem_der(key_pem, "PRIVATE KEY") {
        PrivatePkcs8KeyDer::from(d).into()
    } else if let Some(d) = pem_der(key_pem, "RSA PRIVATE KEY") {
        PrivatePkcs1KeyDer::from(d).into()
    } else if let Some(d) = pem_der(key_pem, "EC PRIVATE KEY") {
        PrivateSec1KeyDer::from(d).into()
    } else {
        return Err("Invalid private key".into());
    };
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
        .map_err(|e| e.to_string())?
        .with_no_client_auth()
        .with_single_cert(vec![CertificateDer::from(cert)], key)
        .map_err(|e| e.to_string())?;
    Ok(Arc::new(cfg))
}

// ====================================================================== HTTPS server

pub struct HttpReq {
    pub method: String,
    /// raw request target (`req.url`)
    pub url: String,
    /// lower-case names; repeated headers joined with ", " (Node does that for unknown headers)
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub remote: String,
}
impl HttpReq {
    pub fn header(&self, k: &str) -> Option<&str> {
        self.headers.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str())
    }
}

pub struct HttpRes {
    pub status: u16,
    pub body: String,
}
pub fn res(status: u16, v: &Value) -> HttpRes {
    HttpRes { status, body: super::sec_common::stringify(v) }
}

pub type PreFn = Arc<dyn Fn(&str) -> Option<HttpRes> + Send + Sync>;
pub type HandleFn = Arc<dyn Fn(HttpReq) -> BoxFut<HttpRes> + Send + Sync>;

pub const MAX_BODY: usize = 16 * 1024 * 1024;

fn reason(code: u16) -> &'static str {
    match code {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        408 => "Request Timeout",
        409 => "Conflict",
        410 => "Gone",
        413 => "Payload Too Large",
        423 => "Locked",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        _ => "Unknown",
    }
}

/// Node 24 bytes of `res.writeHead(code, {...3 headers}); res.end(body)`.
pub fn response_bytes(status: u16, body: &str, keep: bool, date_ms: f64) -> Vec<u8> {
    let mut h = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: application/json\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nDate: {}\r\n",
        reason(status),
        http_date(date_ms)
    );
    if keep {
        h.push_str("Connection: keep-alive\r\nKeep-Alive: timeout=5\r\n");
    } else {
        h.push_str("Connection: close\r\n");
    }
    h.push_str("Transfer-Encoding: chunked\r\n\r\n");
    let mut out = h.into_bytes();
    if !body.is_empty() {
        out.extend(format!("{:x}\r\n", body.len()).into_bytes());
        out.extend_from_slice(body.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"0\r\n\r\n");
    out
}

pub struct Server {
    pub port: u16,
    stop: Arc<tokio::sync::Notify>,
    accept: tokio::task::JoinHandle<()>,
    conns: Arc<Mutex<HashMap<u64, tokio::task::AbortHandle>>>,
}
impl Server {
    /// `server.closeAllConnections(); server.close()`
    pub async fn close(self) {
        self.stop.notify_waiters();
        self.accept.abort();
        let _ = self.accept.await;
        let all: Vec<_> = self.conns.lock().unwrap().drain().map(|(_, h)| h).collect();
        for h in all {
            h.abort();
        }
    }
}

enum Head {
    Req { method: String, url: String, keep: bool, headers: Vec<(String, String)> },
    Bad(u16),
    Closed,
}

async fn read_head<S: tokio::io::AsyncRead + Unpin>(s: &mut S, buf: &mut Vec<u8>) -> Head {
    use tokio::io::AsyncReadExt as _;
    let mut tmp = [0u8; 8192];
    let end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        if buf.len() > 16 * 1024 {
            return Head::Bad(431);
        }
        match s.read(&mut tmp).await {
            Ok(0) | Err(_) => return Head::Closed,
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
        }
    };
    let head = String::from_utf8_lossy(&buf[..end]).into_owned();
    buf.drain(..end);
    let mut lines = head.split("\r\n");
    let first = lines.next().unwrap_or("");
    let mut parts = first.split(' ');
    let (Some(method), Some(url), Some(ver)) = (parts.next(), parts.next(), parts.next()) else { return Head::Bad(400) };
    if !ver.starts_with("HTTP/1.") || method.is_empty() || url.is_empty() {
        return Head::Bad(400);
    }
    let mut headers: Vec<(String, String)> = Vec::new();
    for l in lines.filter(|l| !l.is_empty()) {
        let Some((k, v)) = l.split_once(':') else { return Head::Bad(400) };
        let k = k.trim().to_ascii_lowercase();
        let v = v.trim().to_string();
        if let Some(x) = headers.iter_mut().find(|(n, _)| *n == k) {
            if !matches!(k.as_str(), "content-length" | "host" | "content-type" | "authorization" | "user-agent") {
                x.1 = format!("{}, {v}", x.1);
            }
        } else {
            headers.push((k, v));
        }
    }
    let conn = headers.iter().find(|(k, _)| k == "connection").map(|(_, v)| v.to_ascii_lowercase()).unwrap_or_default();
    let keep = if ver == "HTTP/1.0" { conn.contains("keep-alive") } else { !conn.contains("close") };
    Head::Req { method: method.to_string(), url: url.to_string(), keep, headers }
}

enum Body {
    Ok(Vec<u8>),
    TooLarge,
    Bad,
}

/// Longest chunk-size line / trailer block accepted (Node's HTTP parser limits headers to 16 KB too).
const MAX_CHUNK_LINE: usize = 16 * 1024;

async fn read_body<S: tokio::io::AsyncRead + Unpin>(s: &mut S, buf: &mut Vec<u8>, headers: &[(String, String)]) -> Body {
    use tokio::io::AsyncReadExt as _;
    let mut tmp = [0u8; 65536];
    let get = |k: &str| headers.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
    if get("transfer-encoding").is_some_and(|v| v.to_ascii_lowercase().contains("chunked")) {
        let mut out = Vec::new();
        loop {
            let le = loop {
                if let Some(i) = buf.windows(2).position(|w| w == b"\r\n") {
                    break i;
                }
                if buf.len() > MAX_CHUNK_LINE {
                    return Body::Bad;
                }
                match s.read(&mut tmp).await {
                    Ok(0) | Err(_) => return Body::Bad,
                    Ok(n) => buf.extend_from_slice(&tmp[..n]),
                }
            };
            let line = String::from_utf8_lossy(&buf[..le]).to_string();
            let Ok(size) = usize::from_str_radix(line.split(';').next().unwrap_or("").trim(), 16) else { return Body::Bad };
            buf.drain(..le + 2);
            if size == 0 {
                // trailers until an empty line
                let mut trailers = 0usize;
                loop {
                    if let Some(i) = buf.windows(2).position(|w| w == b"\r\n") {
                        let empty = i == 0;
                        buf.drain(..i + 2);
                        if empty {
                            return Body::Ok(out);
                        }
                        trailers += i + 2;
                        if trailers > MAX_CHUNK_LINE {
                            return Body::Bad;
                        }
                        continue;
                    }
                    if buf.len() > MAX_CHUNK_LINE {
                        return Body::Bad;
                    }
                    match s.read(&mut tmp).await {
                        Ok(0) | Err(_) => return Body::Ok(out),
                        Ok(n) => buf.extend_from_slice(&tmp[..n]),
                    }
                }
            }
            // `size` comes from an unauthenticated peer: compare without adding (a wrapped sum passed the limit and panicked)
            if size > MAX_BODY.saturating_sub(out.len()) {
                return Body::TooLarge;
            }
            while buf.len() < size + 2 {
                match s.read(&mut tmp).await {
                    Ok(0) | Err(_) => return Body::Bad,
                    Ok(n) => buf.extend_from_slice(&tmp[..n]),
                }
            }
            out.extend_from_slice(&buf[..size]);
            buf.drain(..size + 2);
        }
    }
    let n: usize = match get("content-length") {
        None => 0,
        Some(v) => match v.trim().parse() {
            Ok(n) => n,
            Err(_) => return Body::Bad,
        },
    };
    if n > MAX_BODY {
        return Body::TooLarge;
    }
    while buf.len() < n {
        match s.read(&mut tmp).await {
            Ok(0) | Err(_) => return Body::Bad,
            Ok(k) => buf.extend_from_slice(&tmp[..k]),
        }
    }
    Body::Ok(buf.drain(..n).collect())
}

async fn connection(tcp: tokio::net::TcpStream, tls: tokio_rustls::TlsAcceptor, remote: String, pre: PreFn, handle: HandleFn, clock: Arc<dyn Fn() -> f64 + Send + Sync>) {
    use tokio::io::AsyncWriteExt as _;
    let Ok(Ok(mut s)) = tokio::time::timeout(Duration::from_secs(120), tls.accept(tcp)).await else { return };
    let mut buf: Vec<u8> = Vec::new();
    let mut first = true;
    loop {
        // keep-alive: 5 s idle between requests; headersTimeout 10 s; requestTimeout 30 s
        let wait = if first { Duration::from_secs(10) } else { Duration::from_secs(5) };
        first = false;
        if buf.is_empty() {
            let mut one = [0u8; 1];
            use tokio::io::AsyncReadExt as _;
            match tokio::time::timeout(wait, s.read(&mut one)).await {
                Ok(Ok(1)) => buf.push(one[0]),
                _ => return,
            }
        }
        let started = tokio::time::Instant::now();
        let head = match tokio::time::timeout(Duration::from_secs(10), read_head(&mut s, &mut buf)).await {
            Ok(h) => h,
            Err(_) => {
                let _ = s.write_all(b"HTTP/1.1 408 Request Timeout\r\nConnection: close\r\n\r\n").await;
                return;
            }
        };
        let (method, url, keep, headers) = match head {
            Head::Req { method, url, keep, headers } => (method, url, keep, headers),
            Head::Bad(code) => {
                let _ = s.write_all(format!("HTTP/1.1 {code} {}\r\nConnection: close\r\n\r\n", reason(code)).as_bytes()).await;
                return;
            }
            Head::Closed => return,
        };
        if headers.iter().any(|(k, v)| k == "expect" && v.eq_ignore_ascii_case("100-continue")) {
            let _ = s.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").await;
        }
        let early = pre(&remote);
        let (result, keep) = if let Some(r) = early {
            // answered before the body is read (JS: before `for await (const c of req)`); drain it if small
            let left = Duration::from_secs(30).saturating_sub(started.elapsed());
            let ok = matches!(tokio::time::timeout(left, read_body(&mut s, &mut buf, &headers)).await, Ok(Body::Ok(_)));
            (r, keep && ok)
        } else {
            let left = Duration::from_secs(30).saturating_sub(started.elapsed());
            match tokio::time::timeout(left, read_body(&mut s, &mut buf, &headers)).await {
                Err(_) => {
                    let _ = s.write_all(b"HTTP/1.1 408 Request Timeout\r\nConnection: close\r\n\r\n").await;
                    return;
                }
                Ok(Body::Bad) => {
                    let _ = s.write_all(b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n").await;
                    return;
                }
                Ok(Body::TooLarge) => (res(413, &json!({"error": "Too large"})), false),
                Ok(Body::Ok(body)) => (handle(HttpReq { method, url, headers, body, remote: remote.clone() }).await, keep),
            }
        };
        let bytes = response_bytes(result.status, &result.body, keep, clock());
        if s.write_all(&bytes).await.is_err() || s.flush().await.is_err() {
            return;
        }
        if !keep {
            let _ = s.shutdown().await;
            return;
        }
    }
}

/// `https.createServer(...).listen(port, host)`. Err = the io error (`AddrInUse` for EADDRINUSE).
pub async fn serve(host: &str, port: u16, cfg: Arc<rustls::ServerConfig>, pre: PreFn, handle: HandleFn) -> std::io::Result<Server> {
    let listener = tokio::net::TcpListener::bind((host, port)).await?;
    let port = listener.local_addr()?.port();
    let stop = Arc::new(tokio::sync::Notify::new());
    let conns: Arc<Mutex<HashMap<u64, tokio::task::AbortHandle>>> = Arc::new(Mutex::new(HashMap::new()));
    let acceptor = tokio_rustls::TlsAcceptor::from(cfg);
    let (c2, s2) = (conns.clone(), stop.clone());
    let clock: Arc<dyn Fn() -> f64 + Send + Sync> = Arc::new(super::sec_common::now_ms);
    let accept = tokio::spawn(async move {
        let mut next = 0u64;
        loop {
            let (tcp, addr) = tokio::select! {
                r = listener.accept() => match r { Ok(x) => x, Err(_) => continue },
                _ = s2.notified() => return,
            };
            let mut g = c2.lock().unwrap();
            g.retain(|_, h| !h.is_finished());
            if g.len() >= 16 {
                drop(tcp); // maxConnections
                continue;
            }
            next += 1;
            let id = next;
            let remote = addr.ip().to_string();
            let (acc, pre, handle, clock, c3) = (acceptor.clone(), pre.clone(), handle.clone(), clock.clone(), c2.clone());
            let h = tokio::spawn(async move {
                connection(tcp, acc, remote, pre, handle, clock).await;
                c3.lock().unwrap().remove(&id);
            });
            g.insert(id, h.abort_handle());
        }
    });
    Ok(Server { port, stop, accept, conns })
}

// ====================================================================== test channel

fn s(v: &Value) -> String {
    v.as_str().unwrap_or("").to_string()
}

async fn test_op(p: Value) -> Result<Value, Value> {
    use super::watch_sync as w;
    let e = |m: String| json!({"message": m});
    let op = s(&p["op"]);
    let now = p.get("now").and_then(Value::as_f64);
    Ok(match op.as_str() {
        "setRandom" => {
            super::sec_common::set_test_random(p["hex"].as_str().map(super::sec_common::node_hex_decode));
            Value::Null
        }
        "uuid" => json!(random_uuid()),
        "qr" => {
            let m = qr::create(&s(&p["text"]), qr::ecl(&s(&p["ecl"]))).map_err(e)?;
            let (w, px) = qr::render(&m, p["margin"].as_u64().unwrap_or(4) as usize, p["width"].as_u64().unwrap_or(0) as usize);
            json!({"size": m.size, "modules": m.data.iter().map(|b| (b'0' + b) as char).collect::<String>(), "width": w, "pixels": super::sec_common::b64(&px),
                   "url": qr_data_url(&s(&p["text"]), &s(&p["ecl"]), p["margin"].as_u64().unwrap_or(4) as usize, p["width"].as_u64().unwrap_or(0) as usize).map_err(e)?})
        }
        "cert" => {
            set_cert_seed(Some(CertSeed { key_pem: s(&p["key"]), serial: super::sec_common::node_hex_decode(&s(&p["serial"])), time: p["time"].as_f64().unwrap_or(0.0) }));
            let (c, k) = generate_cert(0.0).map_err(e)?;
            json!({"cert": c, "private": k})
        }
        "certSeed" => {
            set_cert_seed(Some(CertSeed { key_pem: s(&p["key"]), serial: super::sec_common::node_hex_decode(&s(&p["serial"])), time: p["time"].as_f64().unwrap_or(0.0) }));
            Value::Null
        }
        "certRandom" => {
            set_cert_seed(None);
            let (c, k) = generate_cert(super::sec_common::now_ms()).map_err(e)?;
            json!({"cert": c, "private": k})
        }
        "isPrivate" => json!(is_private(&s(&p["ip"]))),
        "net" => json!({"hostname": hostname(), "addresses": status_addresses(), "private": private_network_addresses(),
                        "all": network_interfaces().iter().map(|i| json!({"name": i.name, "address": i.address, "internal": i.internal})).collect::<Vec<_>>()}),
        "httpDate" => json!(http_date(p["ms"].as_f64().unwrap_or(0.0))),
        // ---- watch-sync: every call returns {r, s} (result and the state object after the call)
        op if op.starts_with("watch.") => {
            let mut st = p.get("s").cloned().unwrap_or(Value::Null);
            let a = |k: &str| p.get(k).cloned().unwrap_or(Value::Null);
            let r: Result<Value, String> = match &op[6..] {
                "syncable" => Ok(json!(w::syncable(&a("i")))),
                "cleanItem" => Ok(w::clean_item(&a("i"))),
                "sameItem" => Ok(json!(w::same_item(p.get("a").filter(|v| !v.is_null()), p.get("b").filter(|v| !v.is_null())))),
                "newPhoneSync" => Ok(w::new_phone_sync()),
                "phoneSync" => Ok(w::phone_sync(st.clone())),
                "tick" => Ok(super::sec_common::num(w::tick(&mut st, now))),
                "recordLocal" => Ok(json!(w::record_local(&mut st, &a("before"), &a("after"), now))),
                "applyOps" => w::apply_ops(&mut st, &a("watch"), &a("msg"), now),
                "adoptPc" => {
                    w::adopt_pc(&mut st, &a("msg"));
                    Ok(Value::Null)
                }
                "authority" => Ok(w::authority(&st, &a("watch"), &a("phone"))),
                "newPcSync" => Ok(w::new_pc_sync(a("id"))),
                "pcLocalChanged" => Ok(json!(w::pc_local_changed(&mut st, &a("items")))),
                "pcOutbox" => Ok(w::pc_outbox(&st)),
                "pcApplyAuthority" => w::pc_apply_authority(&mut st, &a("items"), &a("msg")),
                _ => Err(format!("unknown op {op}")),
            };
            match r {
                Ok(v) => json!({"ok": true, "r": v, "s": st}),
                Err(m) => json!({"ok": false, "error": m, "s": st}),
            }
        }
        op if op.starts_with("lan.") => super::lan_sync::test_op(&op[4..], &p).await.map_err(e)?,
        _ => return Err(e(format!("unknown op {op}"))),
    })
}

pub fn register(r: &mut Router, ctx: &Arc<Ctx>) {
    if ctx.app.is_some() || !test_mode() {
        return;
    }
    r.handle("__test:sync", |c| async move { test_op(crate::ipc::unwrap(c.arg(0).clone())).await.map(crate::ipc::wrap) });
}
