//! Helpers of the `relay` batch (no JS file of its own):
//! - the crypto of `relay-client.cjs` / RELAY-E2E-FORMAT.md: X25519 (RFC 7748 ladder over `num-bigint`, same clamping and
//!   high-bit masking as OpenSSL), HKDF-SHA256 (one 32-byte block), Ed25519 (ring; RFC 8032 deterministic signatures, the
//!   same bytes as OpenSSL), Node key-format checks (`createPublicKey` / `createPrivateKey` error texts);
//! - JS-semantics helpers (`clean`, JS `trim`, `===` on JSON values, `String(x)` with `undefined`);
//! - the PC half of `watch-sync.cjs` (`newPcSync`, `pcLocalChanged`, `pcOutbox`, `pcApplyAuthority` + `syncable`, `cleanItem`,
//!   `sameItem`, `watchKey`). The phone half (`applyOps`, `authority`, ...) is not used by the PC app and is not ported.
//!   If a later lan-sync port needs watch-sync too, it should call these (`pub`) instead of porting the file again.
//!
//! `undefined` is a missing value (`Option::None` / absent object key); `null` is `Value::Null`.
use super::sec_common::{hex, js_number, num};
use crate::jsutil::{js_string, slice16};
use num_bigint::BigUint;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

// ---------------------------------------------------------------- JS helpers

/// JS `String.prototype.trim` white space (ECMAScript WhiteSpace + LineTerminator).
pub fn js_ws(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}')
}
pub fn js_trim(s: &str) -> &str {
    s.trim_matches(js_ws)
}

/// `String(v)`, with `undefined` for None.
pub fn js_str(v: Option<&Value>) -> String {
    match v {
        None => "undefined".into(),
        Some(v) => js_string(v),
    }
}

/// JS truthiness (None = undefined).
pub fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

/// `a === b` for JSON values: objects/arrays are never the same reference here.
pub fn strict_eq(a: Option<&Value>, b: Option<&Value>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(Value::Null), Some(Value::Null)) => true,
        (Some(Value::Bool(x)), Some(Value::Bool(y))) => x == y,
        (Some(Value::Number(x)), Some(Value::Number(y))) => x.as_f64() == y.as_f64(),
        (Some(Value::String(x)), Some(Value::String(y))) => x == y,
        _ => false,
    }
}

/// `v.k` without the null check (None for non-objects / missing keys).
pub fn get<'a>(v: Option<&'a Value>, k: &str) -> Option<&'a Value> {
    v.and_then(|v| v.as_object()).and_then(|o| o.get(k))
}

/// `v.k` with JS's TypeError for `null` / `undefined`.
pub fn prop<'a>(v: Option<&'a Value>, k: &str) -> Result<Option<&'a Value>, String> {
    match v {
        None => Err(format!("Cannot read properties of undefined (reading '{k}')")),
        Some(Value::Null) => Err(format!("Cannot read properties of null (reading '{k}')")),
        Some(Value::Object(o)) => Ok(o.get(k)),
        Some(_) => Ok(None),
    }
}

/// `a || b`
pub fn or<'a>(a: Option<&'a Value>, b: Option<&'a Value>) -> Option<&'a Value> {
    if truthy(a) {
        a
    } else {
        b
    }
}

/// `a && a.k` (a falsy -> a itself).
pub fn and_get<'a>(a: Option<&'a Value>, k: &str) -> Option<&'a Value> {
    if truthy(a) {
        get(a, k)
    } else {
        a
    }
}

/// relay-client `clean(v, n)`: `String(v ?? '')`, control characters removed, trimmed, `.slice(0, n)` (UTF-16).
pub fn clean(v: Option<&Value>, n: usize) -> String {
    let s = match v {
        None | Some(Value::Null) => String::new(),
        Some(v) => js_string(v),
    };
    let s: String = s.chars().filter(|c| !matches!(*c as u32, 0..=0x1f | 0x7f)).collect();
    slice16(js_trim(&s), n)
}

pub fn sha256hex(b: &[u8]) -> String {
    hex(&Sha256::digest(b))
}

/// `Buffer.from(v, 'base64')` argument check: Node's TypeError text for non-strings (arrays of numbers are bytes).
pub fn buffer_from_b64(v: Option<&Value>) -> Result<Vec<u8>, String> {
    let pre = "The first argument must be of type string or an instance of Buffer, ArrayBuffer, or Array or an Array-like Object. Received ";
    match v {
        Some(Value::String(s)) => Ok(super::sec_common::node_b64_decode(s)),
        None => Err(format!("{pre}undefined")),
        Some(Value::Null) => Err(format!("{pre}null")),
        Some(Value::Number(n)) => Err(format!("{pre}type number ({})", js_string(&Value::Number(n.clone())))),
        Some(Value::Bool(b)) => Err(format!("{pre}type boolean ({b})")),
        Some(Value::Array(a)) => Ok(a.iter().map(|x| (js_number(x) as i64 & 255) as u8).collect()),
        Some(Value::Object(_)) => Err(format!("{pre}an instance of Object")),
    }
}

// ---------------------------------------------------------------- crypto

pub const X25519_PKCS8: [u8; 16] = [0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x6e, 0x04, 0x22, 0x04, 0x20];
pub const ED25519_PKCS8: [u8; 16] = [0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04, 0x20];

/// OpenSSL clamps a generated X25519 private key before storing it (`ecx_gen`).
pub fn clamp(mut k: [u8; 32]) -> [u8; 32] {
    k[0] &= 248;
    k[31] &= 127;
    k[31] |= 64;
    k
}

/// RFC 7748 X25519(k, u). The scalar is clamped and the top bit of u masked (as OpenSSL does).
pub fn x25519(k: &[u8; 32], u: &[u8; 32]) -> [u8; 32] {
    let k = clamp(*k);
    let mut uu = *u;
    uu[31] &= 127;
    let p: BigUint = (BigUint::from(1u32) << 255u32) - BigUint::from(19u32);
    let a24 = BigUint::from(121665u32);
    let add = |a: &BigUint, b: &BigUint| (a + b) % &p;
    let sub = |a: &BigUint, b: &BigUint| (a + &p - b) % &p;
    let mul = |a: &BigUint, b: &BigUint| (a * b) % &p;
    let x1 = BigUint::from_bytes_le(&uu) % &p;
    let (mut x2, mut z2, mut x3, mut z3) = (BigUint::from(1u32), BigUint::from(0u32), x1.clone(), BigUint::from(1u32));
    let mut swap = 0u8;
    for t in (0..255).rev() {
        let kt = (k[t / 8] >> (t % 8)) & 1;
        swap ^= kt;
        if swap == 1 {
            std::mem::swap(&mut x2, &mut x3);
            std::mem::swap(&mut z2, &mut z3);
        }
        swap = kt;
        let a = add(&x2, &z2);
        let aa = mul(&a, &a);
        let b = sub(&x2, &z2);
        let bb = mul(&b, &b);
        let e = sub(&aa, &bb);
        let c = add(&x3, &z3);
        let d = sub(&x3, &z3);
        let da = mul(&d, &a);
        let cb = mul(&c, &b);
        let s1 = add(&da, &cb);
        x3 = mul(&s1, &s1);
        let s2 = sub(&da, &cb);
        z3 = mul(&x1, &mul(&s2, &s2));
        x2 = mul(&aa, &bb);
        z2 = mul(&e, &add(&aa, &mul(&a24, &e)));
    }
    if swap == 1 {
        std::mem::swap(&mut x2, &mut x3);
        std::mem::swap(&mut z2, &mut z3);
    }
    let inv = z2.modpow(&(&p - BigUint::from(2u32)), &p);
    let r = mul(&x2, &inv).to_bytes_le();
    let mut out = [0u8; 32];
    out[..r.len()].copy_from_slice(&r);
    out
}

pub fn x25519_base(k: &[u8; 32]) -> [u8; 32] {
    let mut nine = [0u8; 32];
    nine[0] = 9;
    x25519(k, &nine)
}

/// `crypto.createPublicKey({key: SPKI_PREFIX || raw, format:'der', type:'spki'})` for a 32-byte key type:
/// shorter -> Node's error; longer -> the DER reader takes the declared 32 bytes.
pub fn public_raw(raw: &[u8]) -> Result<[u8; 32], String> {
    if raw.len() < 32 {
        return Err("Failed to read asymmetric key".into());
    }
    let mut k = [0u8; 32];
    k.copy_from_slice(&raw[..32]);
    Ok(k)
}

/// `crypto.createPrivateKey({key: der, format:'der', type:'pkcs8'})` for the 48-byte PKCS#8 v1 Node exports.
pub fn private_raw(der: &[u8], prefix: &[u8; 16]) -> Result<[u8; 32], String> {
    if der.len() < 48 || der[..16] != prefix[..] {
        return Err("Failed to read private key".into());
    }
    let mut k = [0u8; 32];
    k.copy_from_slice(&der[16..48]);
    Ok(k)
}

/// `crypto.diffieHellman` for X25519 (OpenSSL refuses an all-zero shared secret).
pub fn x25519_shared(priv_: &[u8; 32], pub_: &[u8; 32]) -> Result<[u8; 32], String> {
    let s = x25519(priv_, pub_);
    if s.iter().all(|b| *b == 0) {
        return Err("error:1C8000A4:Provider routines::failed during derivation".into());
    }
    Ok(s)
}

/// `crypto.hkdfSync('sha256', ikm, salt, info, 32)`
pub fn hkdf32(ikm: &[u8], salt: &[u8], info: &[u8]) -> Vec<u8> {
    use hmac::{Hmac, Mac};
    type H = Hmac<Sha256>;
    let mut m = <H as Mac>::new_from_slice(salt).expect("hmac key");
    m.update(ikm);
    let prk = m.finalize().into_bytes();
    let mut m = <H as Mac>::new_from_slice(&prk).expect("hmac key");
    m.update(info);
    m.update(&[1]);
    m.finalize().into_bytes().to_vec()
}

pub fn ed25519_public(seed: &[u8; 32]) -> [u8; 32] {
    use ring::signature::KeyPair as _;
    let kp = ring::signature::Ed25519KeyPair::from_seed_unchecked(seed).expect("ed25519 seed");
    let mut out = [0u8; 32];
    out.copy_from_slice(kp.public_key().as_ref());
    out
}

/// `crypto.sign(null, msg, ed25519Key)`
pub fn ed25519_sign(seed: &[u8; 32], msg: &[u8]) -> Vec<u8> {
    let kp = ring::signature::Ed25519KeyPair::from_seed_unchecked(seed).expect("ed25519 seed");
    kp.sign(msg).as_ref().to_vec()
}

/// `crypto.verify(null, msg, ed25519Pub, sig)` (wrong lengths are just `false`, as in Node).
pub fn ed25519_verify(pub_: &[u8; 32], msg: &[u8], sig: &[u8]) -> bool {
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, pub_).verify(msg, sig).is_ok()
}

// ---------------------------------------------------------------- watch-sync (PC side)

pub const SYNC_PROVIDERS: [&str; 3] = ["pc", "upbit", "binance"];

/// `watchKey(i)` = provider + ':' + symbol
pub fn watch_key(i: &Value) -> String {
    format!("{}:{}", js_str(i.get("provider")), js_str(i.get("symbol")))
}

fn sym_ok(s: &str) -> bool {
    let n = s.chars().count();
    (1..=20).contains(&n) && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
}

pub fn syncable(i: Option<&Value>) -> bool {
    truthy(i)
        && matches!(get(i, "provider"), Some(Value::String(p)) if SYNC_PROVIDERS.contains(&p.as_str()))
        && matches!(get(i, "symbol"), Some(Value::String(s)) if sym_ok(s))
}

pub fn clean_item(i: &Value) -> Value {
    let mut tags: Vec<Value> = Vec::new();
    if let Some(Value::Array(a)) = i.get("tags") {
        for t in a {
            if let Value::String(s) = t {
                if s.is_empty() {
                    continue;
                }
                let v = Value::String(slice16(s, 40));
                if !tags.contains(&v) {
                    tags.push(v);
                }
            }
        }
        tags.truncate(20);
    }
    let mut o = Map::new();
    o.insert("symbol".into(), json!(js_str(i.get("symbol"))));
    o.insert("name".into(), json!(slice16(&js_str(or(i.get("name"), i.get("symbol"))), 100)));
    if let Some(p) = i.get("provider") {
        o.insert("provider".into(), p.clone());
    }
    o.insert("tags".into(), Value::Array(tags));
    if let Some(Value::String(c)) = i.get("color") {
        let n = c.chars().count();
        if (2..=10).contains(&n) && c.chars().all(|x| x.is_ascii_lowercase()) {
            o.insert("color".into(), json!(c));
        }
    }
    Value::Object(o)
}

pub fn same_item(a: Option<&Value>, b: Option<&Value>) -> bool {
    let (ta, tb) = (truthy(a), truthy(b));
    if !ta && !tb {
        return true;
    }
    ta && tb
        && strict_eq(get(a, "symbol"), get(b, "symbol"))
        && strict_eq(get(a, "provider"), get(b, "provider"))
        && js_str(or(get(a, "name"), get(a, "symbol"))) == js_str(or(get(b, "name"), get(b, "symbol")))
}

/// `mapOf(list)`: syncable items by key; a later duplicate replaces the value but keeps the first position (JS Map).
pub fn map_of(list: Option<&Value>) -> Map<String, Value> {
    let mut m = Map::new();
    if let Some(Value::Array(a)) = list {
        for i in a {
            if syncable(Some(i)) {
                m.insert(watch_key(i), i.clone());
            }
        }
    }
    m
}

pub fn new_pc_sync(id: &str) -> Map<String, Value> {
    let mut m = Map::new();
    for (k, v) in [("v", json!(2)), ("id", json!(id)), ("seq", json!(0)), ("phone", json!("")), ("baseline", json!({})), ("pending", json!({}))] {
        m.insert(k.into(), v);
    }
    m
}

fn obj_mut<'a>(s: &'a mut Map<String, Value>, k: &str) -> &'a mut Map<String, Value> {
    if !s.get(k).is_some_and(|v| v.is_object()) {
        s.insert(k.into(), json!({}));
    }
    s.get_mut(k).and_then(|v| v.as_object_mut()).unwrap()
}

fn keys_union(a: &Map<String, Value>, b: &Map<String, Value>, c: &Map<String, Value>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for k in a.keys().chain(b.keys()).chain(c.keys()) {
        if !out.contains(k) {
            out.push(k.clone());
        }
    }
    out
}

/// `pcLocalChanged(s, items)`
pub fn pc_local_changed(s: &mut Map<String, Value>, items: Option<&Value>) -> bool {
    let cur = map_of(items);
    let baseline = obj_mut(s, "baseline").clone();
    let pending = obj_mut(s, "pending").clone();
    let mut changed = false;
    for k in keys_union(&baseline, &pending, &cur) {
        let want = cur.get(&k).map(clean_item).unwrap_or(Value::Null);
        let base = baseline.get(&k).filter(|v| truthy(Some(v))).cloned().unwrap_or(Value::Null);
        let p = obj_mut(s, "pending").get(&k).cloned();
        let same = if truthy(p.as_ref()) { same_item(get(p.as_ref(), "item"), Some(&want)) } else { same_item(Some(&base), Some(&want)) };
        if same {
            continue;
        }
        let seq = js_number(s.get("seq").unwrap_or(&Value::Null)) + 1.0;
        s.insert("seq".into(), num(seq));
        obj_mut(s, "pending").insert(k, json!({"seq": num(seq), "item": want}));
        changed = true;
    }
    changed
}

/// `pcOutbox(s)`
pub fn pc_outbox(s: &Map<String, Value>) -> Value {
    let mut ops: Vec<Value> = Vec::new();
    if let Some(Value::Object(p)) = s.get("pending") {
        for (k, e) in p {
            let mut o = Map::new();
            if let Some(seq) = get(Some(e), "seq") {
                o.insert("seq".into(), seq.clone());
            }
            o.insert("k".into(), json!(k));
            if let Some(item) = get(Some(e), "item") {
                o.insert("item".into(), item.clone());
            }
            ops.push(Value::Object(o));
        }
    }
    let n = |v: &Value| v.get("seq").map(js_number).unwrap_or(f64::NAN);
    ops.sort_by(|a, b| (n(a) - n(b)).partial_cmp(&0.0).unwrap_or(std::cmp::Ordering::Equal));
    let mut o = Map::new();
    o.insert("kind".into(), json!("watch"));
    o.insert("v".into(), json!(2));
    o.insert("from".into(), json!("pc"));
    if let Some(id) = s.get("id") {
        o.insert("pc".into(), id.clone());
    }
    o.insert("ops".into(), Value::Array(ops));
    Value::Object(o)
}

/// `pcApplyAuthority(s, items, msg)` -> `{add, remove, rename}`
pub fn pc_apply_authority(s: &mut Map<String, Value>, items: Option<&Value>, msg: Option<&Value>) -> Result<Value, String> {
    let bad = || "watch authority format".to_string();
    if !truthy(msg) || !strict_eq(get(msg, "v"), Some(&json!(2))) {
        return Err(bad());
    }
    let Some(Value::Array(list)) = get(msg, "items") else { return Err(bad()) };
    if list.len() > 1000 {
        return Err(bad());
    }
    let phone = match get(msg, "phone") {
        Some(Value::String(p)) if !p.is_empty() => p.clone(),
        _ => return Err(bad()),
    };
    if truthy(s.get("phone")) && !strict_eq(s.get("phone"), Some(&json!(phone))) {
        s.insert("baseline".into(), json!({}));
        s.insert("pending".into(), json!({}));
    }
    s.insert("phone".into(), json!(phone));
    pc_local_changed(s, items);
    let ack = if strict_eq(get(msg, "pc"), s.get("id")) {
        let a = get(msg, "ack").map(js_number).unwrap_or(f64::NAN);
        if a.is_nan() || a == 0.0 {
            0.0
        } else {
            a
        }
    } else {
        0.0
    };
    obj_mut(s, "pending").retain(|_, p| !(get(Some(p), "seq").map(js_number).unwrap_or(f64::NAN) <= ack));
    let mut next = Map::new();
    for i in list {
        if !truthy(Some(i)) || !matches!(i.get("symbol"), Some(Value::String(_))) {
            continue;
        }
        let c = clean_item(i);
        if syncable(Some(&c)) {
            next.insert(watch_key(&c), c);
        }
    }
    let cur = map_of(items);
    let pending = obj_mut(s, "pending").clone();
    let (mut add, mut remove, mut rename) = (Vec::new(), Vec::new(), Vec::new());
    for k in keys_union(&next, &cur, &Map::new()) {
        if truthy(pending.get(&k)) {
            continue;
        }
        let want = next.get(&k);
        let have = cur.get(&k);
        if same_item(want, have) {
            continue;
        }
        match (want, have) {
            (None, _) => remove.push(json!(k)),
            (Some(w), None) => add.push(w.clone()),
            (Some(w), Some(_)) => rename.push(w.clone()),
        }
    }
    s.insert("baseline".into(), Value::Object(next));
    Ok(json!({"add": add, "remove": remove, "rename": rename}))
}

