//! Port of `srp.cjs` (bundled `secure-remote-password` 0.3 + jsbn): SRP-6a, 2048-bit group, SHA-256.
//! Wire format shared with the Android app: same hex strings for salt / verifier / ephemerals / key / proofs.
//!
//! Pub API (used by pair_code, owner_link, later lan-sync):
//! - `client::{generate_salt, derive_private_key, derive_verifier, generate_ephemeral, derive_session, verify_session}`
//! - `server::{generate_ephemeral, derive_session}`
//! Same argument order and error messages as the JS. Randomness comes from `sec_common::random_bytes` (test seam).
//!
//! Exact JS semantics kept: `SRPInteger` hex lengths (`toHex` pads to the input's length, never truncates),
//! `Buffer.from(hex,'hex')` stopping at the first bad pair / dropping an odd tail, jsbn parsing that skips
//! non-alphanumeric characters and reads a leading '-' as a sign.
//! Known difference: jsbn reads letters g-z in a hex string as digit values 16..35 and corrupts its internal words;
//! Rust rejects such input with "SRP: invalid hex digit" (only reachable with a malformed peer message, which the
//! JS would reject later anyway as a failed proof).
use super::sec_common::{hex, node_hex_decode, random_bytes};
use num_bigint::{BigInt, Sign};
use sha2::{Digest, Sha256};
use std::sync::OnceLock;

type R<T> = Result<T, String>;

#[derive(Clone, Debug)]
struct SrpInt {
    v: BigInt,
    len: Option<usize>,
}

fn jsbn_parse(s: &str) -> R<BigInt> {
    let mut digits: Vec<u8> = Vec::new(); // most significant first after reverse
    let mut neg = false;
    for c in s.chars().rev() {
        match c.to_digit(16) {
            Some(d) => {
                digits.push(d as u8);
                neg = false;
            }
            None if c.is_ascii_alphanumeric() => return Err("SRP: invalid hex digit".into()),
            None => {
                if c == '-' {
                    neg = true;
                }
            }
        }
    }
    digits.reverse();
    let txt: String = digits.iter().map(|d| char::from_digit(*d as u32, 16).unwrap()).collect();
    let mag = if txt.is_empty() { BigInt::from(0) } else { BigInt::parse_bytes(txt.as_bytes(), 16).unwrap() };
    Ok(if neg { -mag } else { mag })
}

fn to_hex_str(v: &BigInt) -> String {
    match v.sign() {
        Sign::Minus => format!("-{}", (-v).to_str_radix(16)),
        _ => v.to_str_radix(16),
    }
}

fn modulo(a: &BigInt, m: &BigInt) -> BigInt {
    let r = a % m;
    if r.sign() == Sign::Minus { r + m } else { r }
}

impl SrpInt {
    fn from_hex(s: &str) -> R<Self> {
        Ok(SrpInt { v: jsbn_parse(s)?, len: Some(crate::jsutil::len16(s)) })
    }
    fn to_hex(&self) -> R<String> {
        let Some(len) = self.len else { return Err("This SRPInteger has no specified length".into()) };
        let h = to_hex_str(&self.v);
        Ok(if h.len() >= len { h } else { format!("{}{}", "0".repeat(len - h.len()), h) })
    }
    fn add(&self, o: &Self) -> Self {
        SrpInt { v: &self.v + &o.v, len: None }
    }
    fn multiply(&self, o: &Self) -> Self {
        SrpInt { v: &self.v * &o.v, len: None }
    }
    fn subtract(&self, o: &Self) -> Self {
        SrpInt { v: &self.v - &o.v, len: self.len }
    }
    fn xor(&self, o: &Self) -> Self {
        SrpInt { v: &self.v ^ &o.v, len: self.len }
    }
    fn modulo(&self, m: &Self) -> Self {
        SrpInt { v: modulo(&self.v, &m.v), len: m.len }
    }
    fn mod_pow(&self, e: &Self, m: &Self) -> Self {
        // jsbn: exponent with bitLength 0 -> 1; otherwise the non-negative residue of base^e
        let v = if e.v.sign() == Sign::NoSign {
            BigInt::from(1)
        } else {
            let base = modulo(&self.v, &m.v);
            let e = e.v.magnitude();
            BigInt::from_biguint(Sign::Plus, base.magnitude().modpow(e, m.v.magnitude()))
        };
        SrpInt { v, len: m.len }
    }
    fn is_zero(&self) -> bool {
        self.v.sign() == Sign::NoSign
    }
}

enum HArg<'a> {
    I(&'a SrpInt),
    S(&'a str),
}

fn h(args: &[HArg]) -> R<SrpInt> {
    let mut d = Sha256::new();
    for a in args {
        match a {
            HArg::I(i) => d.update(node_hex_decode(&i.to_hex()?)),
            HArg::S(s) => d.update(s.as_bytes()),
        }
    }
    SrpInt::from_hex(&hex(&d.finalize()))
}

struct Params {
    n: SrpInt,
    g: SrpInt,
    k: SrpInt,
}

fn params() -> &'static Params {
    static P: OnceLock<Params> = OnceLock::new();
    P.get_or_init(|| {
        let n = SrpInt::from_hex(concat!(
            "AC6BDB41324A9A9BF166DE5E1389582FAF72B6651987EE07FC3192943DB56050A37329CBB4A099ED8193E0757767A13DD52312AB4B03310D",
            "CD7F48A9DA04FD50E8083969EDB767B0CF6095179A163AB3661A05FBD5FAAAE82918A9962F0B93B855F97993EC975EEAA80D740ADBF4FF74",
            "7359D041D5C33EA71D281E446B14773BCA97B43A23FB801676BD207A436C6481F1D2B9078717461A5B9D32E688F87748544523B524B0D57D",
            "5EA77A2775D2ECFA032CFBDBF52FB3786160279004E57AE6AF874E7303CE53299CCC041C7BC308D82A5698F3A8D0C38271AE35F8E9DBFBB6",
            "94B5C803D89F7AE435DE236D525F54759B65E372FCD68EF20FA7111F9E4AFF73"
        ))
        .unwrap();
        let g = SrpInt::from_hex("02").unwrap();
        let k = h(&[HArg::I(&n), HArg::I(&g)]).unwrap();
        Params { n, g, k }
    })
}

fn random_integer(bytes: usize) -> SrpInt {
    SrpInt::from_hex(&hex(&random_bytes(bytes))).unwrap()
}

#[derive(Clone, Debug)]
pub struct Ephemeral {
    pub secret: String,
    pub public: String,
}

#[derive(Clone, Debug)]
pub struct Session {
    pub key: String,
    pub proof: String,
}

fn session_proof(i: &str, s: &SrpInt, a: &SrpInt, b: &SrpInt, k: &SrpInt) -> R<SrpInt> {
    let (n, g, _) = pr(params());
    let hn = h(&[HArg::I(n)])?;
    let hg = h(&[HArg::I(g)])?;
    let hi = h(&[HArg::S(i)])?;
    h(&[HArg::I(&hn.xor(&hg)), HArg::I(&hi), HArg::I(s), HArg::I(a), HArg::I(b), HArg::I(k)])
}
/// (N, g, k) so the formulas below read like the JS
fn pr(p: &Params) -> (&SrpInt, &SrpInt, &SrpInt) {
    (&p.n, &p.g, &p.k)
}

pub mod client {
    use super::*;

    pub fn generate_salt() -> String {
        random_integer(32).to_hex().unwrap()
    }
    pub fn derive_private_key(salt: &str, username: &str, password: &str) -> R<String> {
        let s = SrpInt::from_hex(salt)?;
        let inner = h(&[HArg::S(&format!("{username}:{password}"))])?;
        h(&[HArg::I(&s), HArg::I(&inner)])?.to_hex()
    }
    pub fn derive_verifier(private_key: &str) -> R<String> {
        let (n, g, _) = pr(params());
        g.mod_pow(&SrpInt::from_hex(private_key)?, n).to_hex()
    }
    pub fn generate_ephemeral() -> Ephemeral {
        let (n, g, _) = pr(params());
        let a = random_integer(32);
        Ephemeral { secret: a.to_hex().unwrap(), public: g.mod_pow(&a, n).to_hex().unwrap() }
    }
    pub fn derive_session(a_secret: &str, b_public: &str, salt: &str, username: &str, private_key: &str) -> R<Session> {
        let (n, g, k) = pr(params());
        let a = SrpInt::from_hex(a_secret)?;
        let b = SrpInt::from_hex(b_public)?;
        let s = SrpInt::from_hex(salt)?;
        let x = SrpInt::from_hex(private_key)?;
        let big_a = g.mod_pow(&a, n);
        if b.modulo(n).is_zero() {
            return Err("The server sent an invalid public ephemeral".into());
        }
        let u = h(&[HArg::I(&big_a), HArg::I(&b)])?;
        let sv = b.subtract(&k.multiply(&g.mod_pow(&x, n))).mod_pow(&a.add(&u.multiply(&x)), n);
        let kk = h(&[HArg::I(&sv)])?;
        let m = session_proof(username, &s, &big_a, &b, &kk)?;
        Ok(Session { key: kk.to_hex()?, proof: m.to_hex()? })
    }
    pub fn verify_session(a_public: &str, session: &Session, server_proof: &str) -> R<()> {
        let a = SrpInt::from_hex(a_public)?;
        let m = SrpInt::from_hex(&session.proof)?;
        let k = SrpInt::from_hex(&session.key)?;
        let expected = h(&[HArg::I(&a), HArg::I(&m), HArg::I(&k)])?;
        let actual = SrpInt::from_hex(server_proof)?;
        if !same(&actual, &expected) {
            return Err("Server provided session proof is invalid".into());
        }
        Ok(())
    }
}

/// Proofs are compared without showing in the time taken where they differ.
fn same(a: &SrpInt, b: &SrpInt) -> bool {
    use subtle::ConstantTimeEq as _;
    let (Ok(a), Ok(b)) = (a.to_hex(), b.to_hex()) else { return false };
    let pad = |s: String| format!("{:0>64}", s.trim_start_matches('0'));
    bool::from(pad(a).as_bytes().ct_eq(pad(b).as_bytes()))
}

pub mod server {
    use super::*;

    pub fn generate_ephemeral(verifier: &str) -> R<Ephemeral> {
        let (n, g, k) = pr(params());
        let v = SrpInt::from_hex(verifier)?;
        let b = random_integer(32);
        let big_b = k.multiply(&v).add(&g.mod_pow(&b, n)).modulo(n);
        Ok(Ephemeral { secret: b.to_hex()?, public: big_b.to_hex()? })
    }
    pub fn derive_session(b_secret: &str, a_public: &str, salt: &str, username: &str, verifier: &str, client_proof: &str) -> R<Session> {
        let (n, g, k) = pr(params());
        let b = SrpInt::from_hex(b_secret)?;
        let a = SrpInt::from_hex(a_public)?;
        let s = SrpInt::from_hex(salt)?;
        let v = SrpInt::from_hex(verifier)?;
        let big_b = k.multiply(&v).add(&g.mod_pow(&b, n)).modulo(n);
        if a.modulo(n).is_zero() {
            return Err("The client sent an invalid public ephemeral".into());
        }
        let u = h(&[HArg::I(&a), HArg::I(&big_b)])?;
        let sv = a.multiply(&v.mod_pow(&u, n)).mod_pow(&b, n);
        let kk = h(&[HArg::I(&sv)])?;
        let m = session_proof(username, &s, &a, &big_b, &kk)?;
        let actual = SrpInt::from_hex(client_proof)?;
        if !same(&actual, &m) {
            return Err("Client provided session proof is invalid".into());
        }
        let p = h(&[HArg::I(&a), HArg::I(&m), HArg::I(&kk)])?;
        Ok(Session { key: kk.to_hex()?, proof: p.to_hex()? })
    }
}
