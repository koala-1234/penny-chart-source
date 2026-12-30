//! Port of `pair-code.cjs`: six-digit pairing (SRP over the digits, QR bootstrap sealed with aes-256-gcm).
//! No IPC channels of its own: lan-sync serves `/pair-code/discover|start|finish` with it.
//!
//! Pub API for the lan-sync port:
//! ```ignore
//! let mut pc = PairCode::new(Box::new(|| sec_common::now_ms()));   // `new PairCode({now})`
//! let digits: String = pc.create(qr_json);      // `create(qr)` (qr = the bootstrap object; uses qr.fp / qr.expires / qr.name / qr.port)
//! pc.discover()?; pc.begin(&body, &remote)?; pc.finish(&body, &remote)?;   // -> serde_json::Value replies
//! pc.clear();
//! ```
//! Errors are `PairError { message, status }`; `status` is Some(410) / Some(429) where the JS sets `error.status`.
//! Same messages (main-locale `en103.main.pair.*`), same reply shapes, same bytes given the same random bytes
//! (`sec_common::set_test_random`). `JSON.stringify(qr)` is `sec_common::stringify`.
//! JS quirk kept: a non-string `A` / `proof` that passes the regex through `String()` is accepted by `begin` and
//! fails in `finish` as a proof mismatch.
use super::main_locale::l;
use super::sec_common::{b64, gcm_seal, js_number, node_hex_decode, random_bytes, random_int, stringify, hex};
use super::srp::{client, server};
use crate::jsutil::js_string;
use serde_json::{json, Map, Value};
use std::collections::HashMap;

#[derive(Debug, Clone)]
pub struct PairError {
    pub message: String,
    pub status: Option<u16>,
}
fn perr(m: String) -> PairError {
    PairError { message: m, status: None }
}

struct Active {
    digits: String,
    salt: String,
    identity: String,
    verifier: String,
    qr: Value,
    tries: u32,
    used: bool,
}

struct Sess {
    a: Value,
    secret: String,
    remote: String,
    expires: f64,
}

pub struct PairCode {
    now: Box<dyn Fn() -> f64 + Send + Sync>,
    active: Option<Active>,
    sessions: HashMap<String, Sess>,
}

fn qr_expires(qr: &Value) -> f64 {
    qr.get("expires").map(js_number).unwrap_or(f64::NAN)
}
fn field(qr: &Value, k: &str) -> String {
    qr.get(k).map(js_string).unwrap_or_else(|| "undefined".into())
}
/// `Math.min` (NaN wins, unlike f64::min)
fn js_min(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() { f64::NAN } else { a.min(b) }
}
fn hex_re(v: &Value, n: usize) -> bool {
    let s = js_string(v);
    s.len() == n && s.bytes().all(|b| b.is_ascii_hexdigit())
}

impl PairCode {
    pub fn new(now: Box<dyn Fn() -> f64 + Send + Sync>) -> Self {
        PairCode { now, active: None, sessions: HashMap::new() }
    }
    pub fn clear(&mut self) {
        self.active = None;
        self.sessions.clear();
    }
    /// The active code's digits (lan-sync shows them); None when there is none.
    pub fn digits(&self) -> Option<&str> {
        self.active.as_ref().map(|a| a.digits.as_str())
    }
    pub fn create(&mut self, qr: Value) -> String {
        self.clear();
        let digits = format!("{:06}", random_int(1_000_000));
        let salt = client::generate_salt();
        let identity = format!("penny-six-v1:{}", field(&qr, "fp"));
        let verifier = client::derive_verifier(&client::derive_private_key(&salt, &identity, &digits).unwrap()).unwrap();
        self.active = Some(Active { digits: digits.clone(), salt, identity, verifier, qr, tries: 0, used: false });
        digits
    }
    fn current(&mut self) -> Result<&mut Active, PairError> {
        let now = (self.now)();
        match self.active.as_mut() {
            Some(a) if !a.used && !(now >= qr_expires(&a.qr)) => Ok(a),
            _ => Err(PairError { message: l("en103.main.pair.expired"), status: Some(410) }),
        }
    }
    pub fn discover(&mut self) -> Result<Value, PairError> {
        let a = self.current()?;
        let mut m = Map::new();
        m.insert("app".into(), json!("penny-six-v1"));
        for k in ["name", "fp", "port", "expires"] {
            if let Some(v) = a.qr.get(k) {
                m.insert(k.into(), v.clone());
            }
        }
        Ok(Value::Object(m))
    }
    pub fn begin(&mut self, p: &Value, remote: &str) -> Result<Value, PairError> {
        let now = (self.now)();
        let a = self.current()?;
        if a.tries >= 5 {
            return Err(PairError { message: l("en103.main.pair.tries"), status: Some(429) });
        }
        a.tries += 1;
        let pa = p.get("A").cloned().unwrap_or(Value::Null);
        let pa_or = if falsy(&pa) { json!("") } else { pa.clone() };
        let zero = { let s = js_string(&pa); !s.is_empty() && s.bytes().all(|b| b == b'0') };
        if falsy(p) || !hex_re(&pa_or, 512) || zero {
            return Err(perr(l("en103.main.pair.bad")));
        }
        let e = server::generate_ephemeral(&a.verifier).map_err(perr)?;
        let id = hex(&random_bytes(16));
        let (salt, qexp) = (a.salt.clone(), qr_expires(&a.qr));
        self.sessions.retain(|_, s| !(s.expires <= now));
        self.sessions.insert(id.clone(), Sess { a: pa, secret: e.secret, remote: remote.into(), expires: js_min(qexp, now + 30000.0) });
        Ok(json!({"session": id, "salt": salt, "B": e.public}))
    }
    pub fn finish(&mut self, p: &Value, remote: &str) -> Result<Value, PairError> {
        let now = (self.now)();
        self.current()?;
        let sid = p.get("session").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let ok = matches!(p.get("session"), Some(Value::String(_)))
            && self.sessions.get(&sid).is_some_and(|s| s.remote == remote && !(s.expires <= now));
        if !ok {
            return Err(perr(l("en103.main.pair.reqExpired")));
        }
        let s = self.sessions.remove(&sid).unwrap();
        let proof = p.get("proof").cloned().unwrap_or(Value::Null);
        let empty = json!("");
        if !hex_re(if falsy(&proof) { &empty } else { &proof }, 64) {
            return Err(perr(l("en103.main.pair.mismatch")));
        }
        let a = self.active.as_mut().unwrap();
        let (Some(sa), Some(pf)) = (s.a.as_str(), proof.as_str()) else { return Err(perr(l("en103.main.pair.mismatch"))) };
        let result = server::derive_session(&s.secret, sa, &a.salt, &a.identity, &a.verifier, pf).map_err(|_| perr(l("en103.main.pair.mismatch")))?;
        let iv = random_bytes(12);
        let aad = format!("{}:{}", a.identity, sid);
        let sealed = gcm_seal(&node_hex_decode(&result.key), &iv, aad.as_bytes(), stringify(&a.qr).as_bytes()).map_err(perr)?;
        a.used = true;
        self.sessions.clear();
        Ok(json!({"proof": result.proof, "iv": b64(&iv), "sealed": b64(&sealed)}))
    }
}

fn falsy(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::Bool(b) => !b,
        Value::Number(n) => n.as_f64().is_none_or(|f| f == 0.0 || f.is_nan()),
        Value::String(s) => s.is_empty(),
        _ => crate::ipc::is_undef(v),
    }
}
