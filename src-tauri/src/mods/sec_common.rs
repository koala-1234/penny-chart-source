//! Shared helpers of the `sec` batch (srp / pair-code / owner-link / security). No JS file of its own.
//!
//! Pub API used by the other sec modules and by the later lan-sync / transfer / watch-sync ports:
//! - `random_bytes(n)`: `crypto.randomBytes(n)`. `random_int(max)`: `crypto.randomInt(max)` (Node's algorithm:
//!   6 big-endian random bytes, rejection above `RAND_MAX - RAND_MAX % max`).
//! - `set_test_random(Some(bytes))`: TEST SEAM. Every following `random_bytes`/`random_int` takes its bytes from this
//!   queue (front first) instead of the OS, so the contract test can feed the ORIGINAL JS (monkeypatched
//!   `crypto.randomBytes` / `randomInt`) the same bytes and compare messages byte for byte. `None` = OS again.
//! - `now_ms()`: `Date.now()`. `js_number(v)`: `Number(v)`. `num(f)`: f64 -> JSON number written like JS.
//! - `stringify(v)`: `JSON.stringify(v)` (numbers written as JS writes them; serde_json would write `1.0`/`1e21`;
//!   array-index keys first like JS property order).
//! - `hex(b)`, `node_hex_decode(s)`: `Buffer.toString('hex')` / `Buffer.from(s,'hex')` (stops at the first bad pair).
//! - `node_b64_decode(s)`: `Buffer.from(s,'base64')` (lenient like Node: url-safe chars, no padding, junk skipped).
//! - `gcm_seal(key, iv, aad, plain)` -> ciphertext||tag, `gcm_open(...)`: aes-256-gcm as `crypto.createCipheriv`.
//!
//! Test channel `__test:sec` (registered only when env `PENNY_S10_TEST=1`) exposes these and the srp / pair-code /
//! owner-link functions to `rust-host/tests/contract-s10-sec.cjs`.
use crate::ipc::{Ctx, Router};
use crate::jsutil::js_num;
use base64::Engine as _;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

static TEST_RANDOM: Mutex<Option<VecDeque<u8>>> = Mutex::new(None);

/// TEST SEAM: see the module doc.
pub fn set_test_random(bytes: Option<Vec<u8>>) {
    *TEST_RANDOM.lock().unwrap() = bytes.map(VecDeque::from);
}

/// `crypto.randomBytes(n)`.
pub fn random_bytes(n: usize) -> Vec<u8> {
    if let Some(q) = TEST_RANDOM.lock().unwrap().as_mut() {
        // an exhausted test queue gives zeros: the test then fails visibly instead of silently using OS bytes
        return (0..n).map(|_| q.pop_front().unwrap_or(0)).collect();
    }
    let mut b = vec![0u8; n];
    getrandom::getrandom(&mut b).expect("OS random");
    b
}

/// `crypto.randomInt(max)` (0 <= r < max), same rejection rule as Node.
pub fn random_int(max: u64) -> u64 {
    const RAND_MAX: u64 = 0xFFFF_FFFF_FFFF;
    let limit = RAND_MAX - (RAND_MAX % max);
    loop {
        let b = random_bytes(6);
        let x = b.iter().fold(0u64, |a, &c| (a << 8) | c as u64);
        if x < limit {
            return x % max;
        }
    }
}

pub fn now_ms() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as f64).unwrap_or(0.0)
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// `Buffer.from(s, 'hex')`: pairs until the first pair that is not two hex digits (odd tail dropped).
pub fn node_hex_decode(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len() / 2);
    let d = |c: u8| (c as char).to_digit(16);
    for p in b.chunks_exact(2) {
        match (d(p[0]), d(p[1])) {
            (Some(h), Some(l)) => out.push((h * 16 + l) as u8),
            _ => break,
        }
    }
    out
}

/// `Buffer.from(s, 'base64')`: standard and url-safe alphabets, stops at '=', other characters skipped.
pub fn node_b64_decode(s: &str) -> Vec<u8> {
    let mut bits: u32 = 0;
    let mut n = 0;
    let mut out = Vec::new();
    for c in s.chars() {
        let v = match c {
            'A'..='Z' => c as u32 - 'A' as u32,
            'a'..='z' => c as u32 - 'a' as u32 + 26,
            '0'..='9' => c as u32 - '0' as u32 + 52,
            '+' | '-' => 62,
            '/' | '_' => 63,
            '=' => break,
            _ => continue,
        };
        bits = (bits << 6) | v;
        n += 6;
        if n >= 8 {
            n -= 8;
            out.push((bits >> n) as u8);
            bits &= (1 << n) - 1;
        }
    }
    out
}

pub fn b64(b: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(b)
}

/// `Number(v)` for JSON values (`undefined`/objects -> NaN).
pub fn js_number(v: &Value) -> f64 {
    match v {
        Value::Null => 0.0,
        Value::Bool(b) => *b as u8 as f64,
        Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
        Value::String(s) => str_number(s),
        Value::Array(a) => match a.len() {
            0 => 0.0,
            1 => match &a[0] {
                Value::Null => 0.0,
                Value::Array(_) | Value::String(_) | Value::Number(_) => js_number(&Value::String(crate::jsutil::js_string(&a[0]))),
                _ => f64::NAN,
            },
            _ => f64::NAN,
        },
        Value::Object(_) => f64::NAN,
    }
}

fn str_number(s: &str) -> f64 {
    let t = s.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    if t.is_empty() {
        return 0.0;
    }
    for (p, r) in [("0x", 16), ("0X", 16), ("0o", 8), ("0O", 8), ("0b", 2), ("0B", 2)] {
        if let Some(d) = t.strip_prefix(p) {
            return if !d.is_empty() && d.chars().all(|c| c.is_digit(r)) {
                d.chars().fold(0.0, |a, c| a * r as f64 + c.to_digit(r).unwrap() as f64)
            } else {
                f64::NAN
            };
        }
    }
    match t {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    // Rust also parses "inf"/"nan"/"infinity": only accept JS decimal literal characters
    if !t.chars().all(|c| c.is_ascii_digit() || matches!(c, '.' | 'e' | 'E' | '+' | '-')) {
        return f64::NAN;
    }
    t.parse::<f64>().unwrap_or(f64::NAN)
}

/// f64 -> JSON number as JS would write it (integers without `.0`).
pub fn num(f: f64) -> Value {
    if f.is_finite() && f.fract() == 0.0 && f.abs() < 9.007_199_254_740_992e15 {
        json!(f as i64)
    } else if f.is_finite() {
        json!(f)
    } else {
        Value::Null
    }
}

/// `JSON.stringify(v)`; the codec's `undefined` tag (`{"$x":1}`) is dropped from objects and written `null` in arrays.
pub fn stringify(v: &Value) -> String {
    let mut s = String::new();
    write_json(v, &mut s);
    s
}

fn write_json(v: &Value, out: &mut String) {
    match v {
        Value::Number(n) => {
            if n.is_i64() || n.is_u64() {
                out.push_str(&n.to_string());
            } else {
                let f = n.as_f64().unwrap_or(f64::NAN);
                out.push_str(&if f.is_finite() { js_num(f) } else { "null".into() });
            }
        }
        Value::Array(a) => {
            out.push('[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                if crate::ipc::is_undef(x) {
                    out.push_str("null");
                } else {
                    write_json(x, out);
                }
            }
            out.push(']');
        }
        Value::Object(m) => {
            out.push('{');
            let mut first = true;
            // JS objects list array-index keys first, in numeric order, then the rest in insertion order
            let idx = |k: &str| -> Option<u32> { (k == "0" || !k.starts_with('0')).then(|| k.parse::<u32>().ok()).flatten().filter(|n| *n < u32::MAX) };
            let mut keys: Vec<(&String, &Value)> = m.iter().collect();
            keys.sort_by_key(|(k, _)| match idx(k) {
                Some(n) => (0, n),
                None => (1, 0),
            });
            for (k, x) in keys {
                if crate::ipc::is_undef(x) {
                    continue;
                }
                if !first {
                    out.push(',');
                }
                first = false;
                out.push_str(&Value::String(k.clone()).to_string());
                out.push(':');
                write_json(x, out);
            }
            out.push('}');
        }
        other => out.push_str(&other.to_string()),
    }
}

/// aes-256-gcm encrypt: ciphertext || 16-byte tag (what the JS concatenates).
pub fn gcm_seal(key: &[u8], iv: &[u8], aad: &[u8], plain: &[u8]) -> Result<Vec<u8>, String> {
    use aes_gcm::aead::{Aead, KeyInit, Payload};
    use aes_gcm::{aes::Aes256, AesGcm};
    if key.len() != 32 {
        return Err("Invalid key length".into());
    }
    if iv.len() != 12 {
        return Err("Invalid initialization vector".into());
    }
    let c = AesGcm::<Aes256, aes_gcm::aead::consts::U12>::new_from_slice(key).map_err(|_| "Invalid key length".to_string())?;
    c.encrypt(iv.into(), Payload { msg: plain, aad }).map_err(|_| "encrypt failed".to_string())
}

/// aes-256-gcm decrypt of ciphertext || tag. Error text = Node's `final()` error.
pub fn gcm_open(key: &[u8], iv: &[u8], aad: &[u8], sealed: &[u8]) -> Result<Vec<u8>, String> {
    use aes_gcm::aead::{Aead, KeyInit, Payload};
    use aes_gcm::{aes::Aes256, AesGcm};
    if key.len() != 32 {
        return Err("Invalid key length".into());
    }
    if iv.len() != 12 {
        return Err("Invalid initialization vector".into());
    }
    let c = AesGcm::<Aes256, aes_gcm::aead::consts::U12>::new_from_slice(key).map_err(|_| "Invalid key length".to_string())?;
    c.decrypt(iv.into(), Payload { msg: sealed, aad }).map_err(|_| "Unsupported state or unable to authenticate data".to_string())
}

// ---------------- test channel ----------------

fn s(v: &Value) -> String {
    v.as_str().unwrap_or("").to_string()
}

static PAIRS: Mutex<Option<std::collections::HashMap<String, (super::pair_code::PairCode, Arc<Mutex<f64>>)>>> = Mutex::new(None);

fn pair_err(e: super::pair_code::PairError) -> Value {
    json!({"message": e.message, "status": e.status})
}

async fn test_op(p: Value) -> Result<Value, Value> {
    use super::srp::{client, server, Session};
    let e = |m: String| json!({"message": m});
    let op = s(&p["op"]);
    Ok(match op.as_str() {
        "setRandom" => {
            set_test_random(p["hex"].as_str().map(node_hex_decode));
            Value::Null
        }
        "randomBytes" => json!(hex(&random_bytes(p["n"].as_u64().unwrap_or(0) as usize))),
        "randomInt" => json!(random_int(p["max"].as_u64().unwrap_or(1))),
        "stringify" => json!(stringify(&p["value"])),
        "srp.generateSalt" => json!(client::generate_salt()),
        "srp.derivePrivateKey" => json!(client::derive_private_key(&s(&p["salt"]), &s(&p["username"]), &s(&p["password"])).map_err(e)?),
        "srp.deriveVerifier" => json!(client::derive_verifier(&s(&p["privateKey"])).map_err(e)?),
        "srp.client.generateEphemeral" => {
            let x = client::generate_ephemeral();
            json!({"secret": x.secret, "public": x.public})
        }
        "srp.client.deriveSession" => {
            let x = client::derive_session(&s(&p["a"]), &s(&p["B"]), &s(&p["salt"]), &s(&p["username"]), &s(&p["x"])).map_err(e)?;
            json!({"key": x.key, "proof": x.proof})
        }
        "srp.client.verifySession" => {
            let sess = Session { key: s(&p["session"]["key"]), proof: s(&p["session"]["proof"]) };
            client::verify_session(&s(&p["A"]), &sess, &s(&p["proof"])).map_err(e)?;
            json!(true)
        }
        "srp.server.generateEphemeral" => {
            let x = server::generate_ephemeral(&s(&p["verifier"])).map_err(e)?;
            json!({"secret": x.secret, "public": x.public})
        }
        "srp.server.deriveSession" => {
            let x = server::derive_session(&s(&p["b"]), &s(&p["A"]), &s(&p["salt"]), &s(&p["username"]), &s(&p["verifier"]), &s(&p["proof"])).map_err(e)?;
            json!({"key": x.key, "proof": x.proof})
        }
        "pair.new" => {
            let clock = Arc::new(Mutex::new(js_number(&p["now"])));
            let c2 = clock.clone();
            let pc = super::pair_code::PairCode::new(Box::new(move || *c2.lock().unwrap()));
            PAIRS.lock().unwrap().get_or_insert_with(Default::default).insert(s(&p["id"]), (pc, clock));
            Value::Null
        }
        op if op.starts_with("pair.") => {
            let mut g = PAIRS.lock().unwrap();
            let Some((pc, clock)) = g.get_or_insert_with(Default::default).get_mut(&s(&p["id"])) else { return Err(e("no pair".into())) };
            match op {
                "pair.tick" => {
                    let mut c = clock.lock().unwrap();
                    *c += js_number(&p["ms"]);
                    Value::Null
                }
                "pair.create" => json!(pc.create(p["qr"].clone())),
                "pair.clear" => {
                    pc.clear();
                    Value::Null
                }
                "pair.discover" => pc.discover().map_err(pair_err)?,
                "pair.begin" => pc.begin(&p["p"], &s(&p["remote"])).map_err(pair_err)?,
                "pair.finish" => pc.finish(&p["p"], &s(&p["remote"])).map_err(pair_err)?,
                _ => return Err(e(format!("unknown op {op}"))),
            }
        }
        "owner.seal" => super::owner_link::seal(&p["value"], &s(&p["key"]), &s(&p["aad"])).map_err(e)?,
        "owner.request" => {
            let body = Some(&p["body"]).filter(|b| !b.is_null());
            let peer = Some(&p["peer"]).filter(|b| !b.is_null());
            super::owner_link::request(&s(&p["host"]), &s(&p["path"]), body, peer).await.map_err(e)?
        }
        "owner.discover" => Value::Array(super::owner_link::discover(&s(&p["host"])).await),
        "owner.joinOwner" => {
            let sync = super::owner_link::TestSync::from_json(&p["sync"]);
            super::owner_link::join_owner(&sync, &p["digits"]).await.map_err(e)?
        }
        _ => return Err(e(format!("unknown op {op}"))),
    })
}

pub fn register(r: &mut Router, _ctx: &Arc<Ctx>) {
    if !crate::mods::dev_control::ENABLED || std::env::var("PENNY_S10_TEST").as_deref() != Ok("1") {
        return;
    }
    r.handle("__test:sec", |c| async move { test_op(c.arg(0).clone()).await });

}
