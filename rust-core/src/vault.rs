//! Port of the crypto and pure logic of vault.cjs (strong-mode key vault): scrypt+HKDF key derivation, AES-256-GCM seal/open,
//! blob sniffing, passphrase assessment, vault.json validation, secret-file inventory. Electron/safeStorage/windows/IPC and the
//! localized messages stay in the JS proxy; this file never logs keys or plaintext and wipes derived secrets.
use hkdf::Hkdf;
use scrypt::{scrypt, Params};
use sha2::Sha256;
use unicode_normalization::UnicodeNormalization;
use zeroize::Zeroizing;
use aes_gcm::{aead::{Aead, KeyInit, Payload}, Aes256Gcm, Nonce};

pub const MAGIC: &[u8] = b"PNV1";
pub const WRAP_MAGIC: &[u8] = b"PNW1";
pub const NONCE: usize = 12;
pub const TAG: usize = 16;
pub const MAX_N: u64 = 262144;
/// Files whose stored secrets move into the vault when it is turned on (and that the inventory lists). relay.json and
/// lan-sync.json stay out on purpose; turning the vault off converts every vault blob of the profile, listed or not.
pub const SECRET_FILES: [&str; 10] = ["settings.json", "alpaca.json", "broker-settings.json", "discord-settings.json", "grok-connection.json", "grok-settings.json", "ai-settings.json", "fmp-settings.json", "dart-settings.json", "coinflow-settings.json"];
/// base64 of any blob starts with this when the blob starts with MAGIC: a cheap test before a file is parsed
pub const B64_MARK: &str = "UE5WM";
const KEK_INFO: &[u8] = b"penny-vault/kek/v1";

/// Same messages Node's crypto throws, because callers only see `e.message`.
pub const ERR_CORRUPT: &str = "corrupt";
pub const ERR_AUTH: &str = "Unsupported state or unable to authenticate data";

/// scrypt(NFKC passphrase, salt, N,r,p) -> HKDF-SHA256(salt = pepper, info = penny-vault/kek/v1) -> 32 bytes.
pub fn derive_kek(passphrase: &str, salt: &[u8], pepper: &[u8], n: u64, r: u32, p: u32) -> Result<Zeroizing<Vec<u8>>, String> {
    // vault.json is a plain file: a damaged one must not ask for more memory than the PC has (the app would end). Node's
    // scryptSync has the same kind of limit (maxmem). The vault itself uses N=131072, r=8, p=1 (128 MB).
    if n < 2 || !n.is_power_of_two() || n > 1 << 20 || !(1..=16).contains(&r) || !(1..=16).contains(&p) || 128 * n * u64::from(r) > 1 << 30 {
        return Err("Invalid scrypt parameters".into());
    }
    let params = Params::new(n.trailing_zeros() as u8, r, p, 32).map_err(|_| "Invalid scrypt parameters".to_string())?;
    let pw: Zeroizing<Vec<u8>> = Zeroizing::new(passphrase.nfkc().collect::<String>().into_bytes());
    let mut root = Zeroizing::new(vec![0u8; 32]);
    scrypt(&pw, salt, &params, &mut root).map_err(|e| e.to_string())?;
    let mut kek = Zeroizing::new(vec![0u8; 32]);
    Hkdf::<Sha256>::new(Some(pepper), &root).expand(KEK_INFO, &mut kek).map_err(|e| e.to_string())?;
    Ok(kek)
}

/// nonce(12) | ciphertext | tag(16). `nonce` is injected only by tests; production passes None (random).
pub fn gcm_seal(key: &[u8], plain: &[u8], aad: &[u8], nonce: Option<&[u8]>) -> Result<Vec<u8>, String> {
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| "Invalid key length".to_string())?;
    let mut n = [0u8; NONCE];
    match nonce {
        Some(x) if x.len() == NONCE => n.copy_from_slice(x),
        Some(_) => return Err("Invalid nonce length".into()),
        None => getrandom_fill(&mut n)?,
    }
    let ct = cipher.encrypt(Nonce::from_slice(&n), Payload { msg: plain, aad }).map_err(|_| "encrypt failed".to_string())?;
    let mut out = Vec::with_capacity(NONCE + ct.len());
    out.extend_from_slice(&n);
    out.extend_from_slice(&ct);
    Ok(out)
}

pub fn gcm_open(key: &[u8], blob: &[u8], aad: &[u8]) -> Result<Zeroizing<Vec<u8>>, String> {
    if blob.len() < NONCE + TAG { return Err(ERR_CORRUPT.into()); }
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| "Invalid key length".to_string())?;
    cipher.decrypt(Nonce::from_slice(&blob[..NONCE]), Payload { msg: &blob[NONCE..], aad }).map(Zeroizing::new).map_err(|_| ERR_AUTH.to_string())
}

// OS randomness without another crate: aes-gcm re-exports rand_core's OsRng under the `getrandom` feature (on by default).
fn getrandom_fill(buf: &mut [u8]) -> Result<(), String> {
    use aes_gcm::aead::rand_core::RngCore;
    aes_gcm::aead::OsRng.try_fill_bytes(buf).map_err(|e| e.to_string())
}
pub fn random_bytes(n: usize) -> Result<Vec<u8>, String> { let mut v = vec![0u8; n]; getrandom_fill(&mut v)?; Ok(v) }

pub fn is_vault_blob(b: &[u8]) -> bool { b.len() >= MAGIC.len() + NONCE + TAG && &b[..MAGIC.len()] == MAGIC }
pub fn is_dpapi_blob(b: &[u8]) -> bool { b.len() >= 3 + NONCE + TAG && &b[..3] == b"v10" }

pub fn delay_for(n: u64) -> u64 { if n < 3 { 0 } else if n < 5 { 5000 } else if n < 8 { 30000 } else if n < 10 { 300000 } else { 900000 } }

// ---------------------------------------------------------------- passphrase policy
const COMMON: [&str; 19] = ["password", "passw0rd", "qwerty", "letmein", "welcome", "admin", "login", "iloveyou", "monkey", "dragon", "football", "abc123", "123456", "12345678", "111111", "000000", "1q2w3e", "asdfgh", "zxcvbn"];
const COMMON_APP: [&str; 5] = ["pennychart", "penny", "trading", "stock", "bitcoin"];

pub struct Assessment { pub length: usize, pub bits: i64, pub score: u8, pub ok: bool, pub code: &'static str, pub hits: u32 }

/// JS `\s`: differs from char::is_whitespace (U+FEFF yes, U+0085 no).
fn js_space(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}') || ('\u{2000}'..='\u{200a}').contains(&c)
}
fn js_punct(c: char) -> bool { matches!(c, '!'..='/' | ':'..='@' | '['..='`' | '{'..='~') }

/// Codes: short, repeat, sequence, weak_common (ok=false, hits>0), weak, good, strong. JS maps them to its localized messages.
/// `extra_common` = the localized words the JS list adds (L("ui...") entries).
pub fn assess(input: &str, extra_common: &[String]) -> Assessment {
    let p: String = input.nfkc().collect();
    let chars: Vec<char> = p.chars().collect();
    let len = chars.len();
    let mk = |code, bits, score, ok, hits| Assessment { length: len, bits, score, ok, code, hits };
    if len < 12 { return mk("short", 0, 0, false, 0); }
    let unique = { let mut v = chars.clone(); v.sort_unstable(); v.dedup(); v.len() };
    if unique < 6 || (unique as f64) / (len as f64) < 0.4 { return mk("repeat", 0, 0, false, 0); }
    let compact: String = p.to_lowercase().chars().filter(|c| !js_space(*c)).collect();
    if ["0123456789", "1234567890", "abcdefghij", "qwertyuiop", "asdfghjkl", "zxcvbnm"].iter().any(|s| compact.starts_with(s)) { return mk("sequence", 0, 0, false, 0); }
    let mut pool = 0u32;
    if chars.iter().any(|c| c.is_ascii_lowercase()) { pool += 26; }
    if chars.iter().any(|c| c.is_ascii_uppercase()) { pool += 26; }
    if chars.iter().any(|c| c.is_ascii_digit()) { pool += 10; }
    if chars.iter().any(|c| js_punct(*c)) { pool += 33; }
    if chars.iter().any(|c| !c.is_ascii()) { pool += 1500; }
    if chars.iter().any(|c| js_space(*c)) { pool += 1; }
    let mut bits = (pool.max(2) as f64).log2() * (len.min(unique * 2) as f64);
    let hits = COMMON.iter().chain(COMMON_APP.iter()).copied().chain(extra_common.iter().map(|s| s.as_str())).filter(|w| compact.contains(w)).count() as u32;
    bits -= ((hits * 18).min(54)) as f64;
    let bits = ((bits + 0.5).floor() as i64).max(0); // Math.round: halves go up
    let score = if bits < 40 { 0 } else if bits < 50 { 1 } else if bits < 60 { 2 } else if bits < 75 { 3 } else { 4 };
    let ok = bits >= 60;
    let code = if ok { if score == 4 { "strong" } else { "good" } } else if hits > 0 { "weak_common" } else { "weak" };
    mk(code, bits, score, ok, hits)
}

// ---------------------------------------------------------------- vault.json
/// Same checks as vault.cjs load(): the file text parses and describes a usable strong-mode vault.
pub fn validate_meta(text: &str) -> bool {
    use serde_json::Value;
    let Ok(m) = serde_json::from_str::<Value>(text) else { return false };
    let Some(o) = m.as_object() else { return false };
    let int = |v: Option<&Value>| v.and_then(Value::as_f64).filter(|f| f.fract() == 0.0).map(|f| f as i64);
    let none = serde_json::Map::new();
    let k = match o.get("kdf") { Some(Value::Object(k)) => k, _ => &none }; // any other value behaves like {} (alg check fails)
    let s = |key: &str| matches!(o.get(key), Some(Value::String(_)));
    o.get("version").and_then(Value::as_f64) == Some(1.0) && o.get("mode").and_then(Value::as_str) == Some("strong") && s("salt") && s("pepper") && s("wrapped")
        && k.get("alg").and_then(Value::as_str) == Some("scrypt")
        && int(k.get("N")).map_or(false, |n| n >= 16384 && n as u64 <= MAX_N && (n & (n - 1)) == 0)
        && int(k.get("r")) == Some(8) && int(k.get("p")).map_or(false, |p| (1..=4).contains(&p))
}

// ---------------------------------------------------------------- inventory
fn is_b64_shape(v: &str) -> Option<&str> {
    let body = v.strip_prefix("enc:").unwrap_or(v);
    let t = body.trim_end_matches('=');
    if body.len() - t.len() > 2 || t.len() < 20 { return None; }
    t.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/').then_some(t)
}
/// Leading bytes of Node's lenient Buffer.from(s,'base64') for an already shape-checked string (only the prefix is needed).
fn b64_prefix(t: &str, want: usize) -> Vec<u8> {
    let val = |b: u8| match b { b'A'..=b'Z' => b - b'A', b'a'..=b'z' => b - b'a' + 26, b'0'..=b'9' => b - b'0' + 52, b'+' => 62, _ => 63 };
    let (mut out, mut acc, mut nb) = (Vec::new(), 0u32, 0);
    for b in t.bytes() {
        acc = (acc << 6) | val(b) as u32; nb += 6;
        if nb >= 8 { nb -= 8; out.push((acc >> nb) as u8); acc &= (1 << nb) - 1; if out.len() >= want { break; } }
    }
    out
}
fn key_is_secretish(k: &str) -> bool { let l = k.to_lowercase(); ["secret", "token", "key", "encrypted", "webhook"].iter().any(|w| l.contains(w)) }

/// Per secret file: how many values are DPAPI / vault / legacy-plain protected. Rows with no hits are left out (like the JS).
pub fn inventory(dir: &std::path::Path) -> Vec<(String, u32, u32, u32)> {
    fn walk(v: &serde_json::Value, k: &str, c: &mut (u32, u32, u32)) {
        use serde_json::Value::*;
        match v {
            String(s) => {
                if s.starts_with("b64:") && key_is_secretish(k) { c.2 += 1; return; }
                if let Some(t) = is_b64_shape(s) {
                    // full blob length matters for the "min length" test: n data chars decode to floor(6n/8) bytes
                    let total = t.len() * 6 / 8;
                    let head = b64_prefix(t, 4);
                    if total >= MAGIC.len() + NONCE + TAG && head == MAGIC { c.1 += 1 }
                    else if total >= 3 + NONCE + TAG && head.len() >= 3 && &head[..3] == b"v10" { c.0 += 1 }
                }
            }
            Array(a) => a.iter().for_each(|x| walk(x, k, c)),
            Object(o) => o.iter().for_each(|(kk, x)| walk(x, kk, c)),
            _ => {}
        }
    }
    let mut rows = Vec::new();
    for name in SECRET_FILES {
        let Ok(text) = std::fs::read_to_string(dir.join(name)) else { continue };
        let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) else { continue };
        let mut c = (0, 0, 0);
        walk(&json, "", &mut c);
        if c.0 + c.1 + c.2 > 0 { rows.push((name.to_string(), c.0, c.1, c.2)); }
    }
    rows
}
