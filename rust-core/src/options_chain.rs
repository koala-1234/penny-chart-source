//! Port of options-chain.cjs: per expiry the call / put wall, max pain, ATM IV, 25-delta skew and the GEX profile, from Yahoo's
//! v7 options chain (cookie + crumb through yahoo_auth) with Nasdaq's chain as the open-interest fallback; memory + one JSON per
//! symbol / expiry set (fresh 6 h and until the next 21:00 UTC; stale copy on a network error).
//! The numbers are Black-Scholes on f64 with the same operation order as the JS; Math.exp / Math.log are V8's fdlibm routines
//! (see `fd`), because the platform libm may differ in the last bit and the results are compared bit for bit.
//! Needs the yahoo_auth feature (cookie + crumb).
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;

#[cfg(not(feature = "yahoo_auth"))]
compile_error!("feature options_chain needs feature yahoo_auth (Yahoo cookie + crumb)");

#[path = "mkt_util.rs"]
mod util;
#[path = "prefs_jsjson.rs"]
mod jsjson;
pub use util::JsErr;
use util::{enc, f, fetch_json, iso, ymd_dow, Flight};

const FRESH_FOR: f64 = 6.0 * 3600e3;
/// 4.1.0: while the US market is open (weekdays 13:30-21:15 UTC, covers summer and winter time) volumes move: 15 minutes
const FRESH_OPEN: f64 = 15.0 * 60e3;
fn fresh_for(now: f64) -> f64 {
    let ms = now - (now / DAY).floor() * DAY;
    let dow = ymd_dow(now).3;
    if dow != 0 && dow != 6 && ms >= 13.5 * 3600e3 && ms < 21.25 * 3600e3 { FRESH_OPEN } else { FRESH_FOR }
}
const MISS_FOR: f64 = 10.0 * 60e3;
const DAY: f64 = 864e5;
const CLOSE_UTC: f64 = 21.0 * 3600e3;
const RATE: f64 = 0.04;
const SCAN_MAX: usize = 12;
const MIN_STRIKES: f64 = 10.0;

/// fdlibm exp / log as V8 ships them (src/base/ieee754.cc), so Math.exp and Math.log agree bit for bit.
pub mod fd {
    const LN2_HI: f64 = 6.931_471_803_691_238_164_90e-01;
    const LN2_LO: f64 = 1.908_214_929_270_587_700_02e-10;
    const INVLN2: f64 = 1.442_695_040_888_963_387_00e+00;
    const P1: f64 = 1.666_666_666_666_660_190_37e-01;
    const P2: f64 = -2.777_777_777_701_559_338_42e-03;
    const P3: f64 = 6.613_756_321_437_934_361_17e-05;
    const P4: f64 = -1.653_390_220_546_525_153_90e-06;
    const P5: f64 = 4.138_136_797_057_238_460_39e-08;
    const O_THRESHOLD: f64 = 7.097_827_128_933_839_730_96e+02;
    const U_THRESHOLD: f64 = -7.451_332_191_019_411_084_20e+02;
    const TWOM1000: f64 = 9.332_636_185_032_188_789_90e-302;

    fn hi(x: f64) -> i32 {
        (x.to_bits() >> 32) as i32
    }
    fn lo(x: f64) -> u32 {
        x.to_bits() as u32
    }
    fn with_hi(x: f64, h: i32) -> f64 {
        f64::from_bits(((h as u32 as u64) << 32) | (x.to_bits() & 0xffff_ffff))
    }

    pub fn exp(x0: f64) -> f64 {
        // V8 (base/ieee754.cc) returns the correctly rounded E for exactly 1
        if x0 == 1.0 {
            return std::f64::consts::E;
        }
        let mut x = x0;
        let (mut hi_, mut lo_) = (0.0f64, 0.0f64);
        let mut k: i32 = 0;
        let mut hx = hi(x) as u32;
        let xsb = ((hx >> 31) & 1) as usize;
        hx &= 0x7fff_ffff;
        if hx >= 0x4086_2E42 {
            if hx >= 0x7ff0_0000 {
                if ((hx & 0xfffff) | lo(x)) != 0 {
                    return x + x;
                }
                return if xsb == 0 { x } else { 0.0 };
            }
            if x > O_THRESHOLD {
                return f64::INFINITY;
            }
            if x < U_THRESHOLD {
                return 0.0;
            }
        }
        if hx > 0x3fd6_2e42 {
            if hx < 0x3FF0_A2B2 {
                let (h, l) = if xsb == 0 { (x - LN2_HI, LN2_LO) } else { (x + LN2_HI, -LN2_LO) };
                hi_ = h;
                lo_ = l;
                k = 1 - xsb as i32 - xsb as i32;
            } else {
                k = (INVLN2 * x + if xsb == 0 { 0.5 } else { -0.5 }) as i32;
                let t = k as f64;
                hi_ = x - t * LN2_HI;
                lo_ = t * LN2_LO;
            }
            x = hi_ - lo_;
        } else if hx < 0x3e30_0000 {
            if 1.0e300 + x > 1.0 {
                return 1.0 + x;
            }
        } else {
            k = 0;
        }
        let t = x * x;
        let twopk = if k >= -1021 { f64::from_bits(((0x3ff + k as i64) as u64) << 52) } else { f64::from_bits(((0x3ff + (k + 1000) as i64) as u64) << 52) };
        let c = x - t * (P1 + t * (P2 + t * (P3 + t * (P4 + t * P5))));
        if k == 0 {
            return 1.0 - ((x * c) / (c - 2.0) - x);
        }
        let y = 1.0 - ((lo_ - (x * c) / (2.0 - c)) - hi_);
        if k >= -1021 {
            if k == 1024 {
                return y * 2.0 * f64::from_bits(0x7fe0_0000_0000_0000);
            }
            y * twopk
        } else {
            y * twopk * TWOM1000
        }
    }

    pub fn log(x0: f64) -> f64 {
        const TWO54: f64 = 1.801_439_850_948_198_400_00e+16;
        const LG1: f64 = 6.666_666_666_666_735_130e-01;
        const LG2: f64 = 3.999_999_999_940_941_908e-01;
        const LG3: f64 = 2.857_142_874_366_239_149e-01;
        const LG4: f64 = 2.222_219_843_214_978_396e-01;
        const LG5: f64 = 1.818_357_216_161_805_012e-01;
        const LG6: f64 = 1.531_383_769_920_937_332e-01;
        const LG7: f64 = 1.479_819_860_511_658_591e-01;
        let mut x = x0;
        let mut hx = hi(x);
        let lx = lo(x);
        let mut k: i32 = 0;
        if hx < 0x0010_0000 {
            if ((hx & 0x7fff_ffff) as u32 | lx) == 0 {
                return f64::NEG_INFINITY;
            }
            if hx < 0 {
                return f64::NAN;
            }
            k -= 54;
            x *= TWO54;
            hx = hi(x);
        }
        if hx >= 0x7ff0_0000 {
            return x + x;
        }
        k += (hx >> 20) - 1023;
        hx &= 0x000f_ffff;
        let mut i = (hx + 0x95f64) & 0x10_0000;
        x = with_hi(x, hx | (i ^ 0x3ff0_0000));
        k += i >> 20;
        let f = x - 1.0;
        if (0x000f_ffff & (2 + hx)) < 3 {
            if f == 0.0 {
                if k == 0 {
                    return 0.0;
                }
                let dk = k as f64;
                return dk * LN2_HI + dk * LN2_LO;
            }
            let r = f * f * (0.5 - 0.333_333_333_333_333_33 * f);
            if k == 0 {
                return f - r;
            }
            let dk = k as f64;
            return dk * LN2_HI - ((r - dk * LN2_LO) - f);
        }
        let s = f / (2.0 + f);
        let dk = k as f64;
        let z = s * s;
        i = hx - 0x6147a;
        let w = z * z;
        let j = 0x6b851 - hx;
        let t1 = w * (LG2 + w * (LG4 + w * LG6));
        let t2 = z * (LG1 + w * (LG3 + w * (LG5 + w * LG7)));
        i |= j;
        let r = t2 + t1;
        if i > 0 {
            let hfsq = 0.5 * f * f;
            if k == 0 {
                f - (hfsq - s * (hfsq + r))
            } else {
                dk * LN2_HI - ((hfsq - (s * (hfsq + r) + dk * LN2_LO)) - f)
            }
        } else if k == 0 {
            f - s * (f - r)
        } else {
            dk * LN2_HI - ((s * (f - r) - dk * LN2_LO) - f)
        }
    }
}

// ---- Black-Scholes (q = 0), the JS formulas with the same operation order
fn erf(x: f64) -> f64 {
    let t = 1.0 / (1.0 + 0.3275911 * x.abs());
    let y = 1.0 - (((((1.061405429 * t - 1.453152027) * t) + 1.421413741) * t - 0.284496736) * t + 0.254829592) * t * fd::exp(-x * x);
    if x >= 0.0 { y } else { -y }
}
fn ncdf(x: f64) -> f64 {
    0.5 * (1.0 + erf(x / std::f64::consts::SQRT_2))
}
pub fn bs_delta(call: bool, s: f64, k: f64, t: f64, iv: f64, r: f64) -> Option<f64> {
    if !(s > 0.0 && k > 0.0 && t > 0.0 && iv > 0.0) {
        return None;
    }
    let d1 = (fd::log(s / k) + (r + iv * iv / 2.0) * t) / (iv * t.sqrt());
    Some(if call { ncdf(d1) } else { ncdf(d1) - 1.0 })
}
pub fn bs_gamma(s: f64, k: f64, t: f64, iv: f64, r: f64) -> f64 {
    if !(s > 0.0 && k > 0.0 && t > 0.0 && iv > 0.0) {
        return 0.0;
    }
    let sq = iv * t.sqrt();
    let d1 = (fd::log(s / k) + (r + iv * iv / 2.0) * t) / sq;
    fd::exp(-d1 * d1 / 2.0) / (2.0 * std::f64::consts::PI).sqrt() / (s * sq)
}
pub fn bs_price(call: bool, s: f64, k: f64, t: f64, iv: f64, r: f64) -> f64 {
    let sq = iv * t.sqrt();
    let d1 = (fd::log(s / k) + (r + iv * iv / 2.0) * t) / sq;
    let d2 = d1 - sq;
    let df = fd::exp(-r * t);
    if call { s * ncdf(d1) - k * df * ncdf(d2) } else { k * df * ncdf(-d2) - s * ncdf(-d1) }
}
/// the IV that gives a price (bisection, 1 %..500 %); None when the price is not above intrinsic value
pub fn implied_vol(call: bool, price: f64, s: f64, k: f64, t: f64, r: f64) -> Option<f64> {
    if !(price > 0.0 && s > 0.0 && k > 0.0 && t > 0.0) {
        return None;
    }
    let lo0 = bs_price(call, s, k, t, 0.01, r);
    let hi0 = bs_price(call, s, k, t, 5.0, r);
    if !(price > lo0 && price < hi0) {
        return None;
    }
    let (mut lo, mut hi) = (0.01, 5.0);
    for _ in 0..60 {
        let m = (lo + hi) / 2.0;
        if bs_price(call, s, k, t, m, r) > price {
            hi = m;
        } else {
            lo = m;
        }
    }
    Some((lo + hi) / 2.0)
}

/// years to expiry: Yahoo stamps the expiry at 00:00 UTC; options stop at the 16:00 ET close (~21:00 UTC). At least 2 hours.
pub fn years_to(expiry: f64, now: f64) -> f64 {
    let t = (expiry * 1000.0 + CLOSE_UTC - now) / (365.0 * DAY);
    // Math.max: a NaN argument makes the result NaN (f64::max would skip it)
    if t.is_nan() { t } else { f64::max(2.0 / 24.0 / 365.0, t) }
}

/// Math.round
fn js_round(x: f64) -> f64 {
    if !x.is_finite() {
        return x;
    }
    let fl = x.floor();
    if x - fl >= 0.5 { fl + 1.0 } else { fl }
}

// ---- contracts as Yahoo gives them
#[derive(Clone, Debug)]
pub struct C {
    pub strike: f64,
    pub oi: f64,
    /// impliedVolatility when it is a JSON number (anything else is "missing")
    pub iv: Option<f64>,
    pub bid: f64,
    /// contracts traded in the session
    pub vol: f64,
    /// price used for the premium: bid / ask middle, else the last trade, else 0
    pub px: f64,
}
fn oi_of(v: Option<&Value>) -> f64 {
    let n = f(v);
    (if n.is_nan() || n == 0.0 { 0.0 } else { n }).max(0.0)
}
fn parse_list(v: Option<&Value>) -> Vec<C> {
    v.and_then(|a| a.as_array())
        .map(|a| {
            a.iter()
                .map(|c| C {
                    strike: match jsjson::get(c, "strike") {
                        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
                        _ => f64::NAN,
                    },
                    oi: oi_of(jsjson::get(c, "openInterest")),
                    iv: match jsjson::get(c, "impliedVolatility") {
                        Some(Value::Number(n)) => n.as_f64(),
                        _ => None,
                    },
                    bid: f(jsjson::get(c, "bid")),
                    vol: oi_of(jsjson::get(c, "volume")),
                    px: {
                        let (b, a, l) = (f(jsjson::get(c, "bid")), f(jsjson::get(c, "ask")), f(jsjson::get(c, "lastPrice")));
                        if b > 0.0 && a >= b { (b + a) / 2.0 } else if l > 0.0 { l } else { 0.0 }
                    },
                })
                .collect()
        })
        .unwrap_or_default()
}
fn valid_iv(c: &C) -> bool {
    matches!(c.iv, Some(x) if x.is_finite() && (0.01..=5.0).contains(&x))
}
fn same(a: f64, b: f64) -> bool {
    a == b
}
/// [...new Set(strikes)]: first occurrence order, NaN once
fn unique(vals: impl Iterator<Item = f64>) -> Vec<f64> {
    let mut out: Vec<f64> = vec![];
    for v in vals {
        if !out.iter().any(|o| *o == v || (o.is_nan() && v.is_nan())) {
            out.push(v);
        }
    }
    out
}

fn wall(list: &[C]) -> Option<(f64, f64)> {
    let mut best: Option<&C> = None;
    for c in list {
        if c.oi > 0.0 && best.map_or(true, |b| c.oi > b.oi) {
            best = Some(c);
        }
    }
    best.map(|b| (b.strike, b.oi))
}
fn wall_value(w: Option<(f64, f64)>) -> Value {
    match w {
        Some((s, o)) => json!({"strike": jsjson::num(s), "oi": jsjson::num(o)}),
        None => Value::Null,
    }
}

pub fn max_pain(calls: &[C], puts: &[C]) -> Option<f64> {
    let mut strikes: Vec<f64> = unique(calls.iter().chain(puts.iter()).map(|c| c.strike)).into_iter().filter(|s| s.is_finite()).collect();
    strikes.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let (mut best, mut best_pain) = (None, f64::INFINITY);
    for &k in &strikes {
        let mut p = 0.0;
        for c in calls {
            if k > c.strike {
                p += c.oi * (k - c.strike);
            }
        }
        for c in puts {
            if c.strike > k {
                p += c.oi * (c.strike - k);
            }
        }
        if p < best_pain {
            best_pain = p;
            best = Some(k);
        }
    }
    best
}

/// the IV at a target delta: between the two strikes whose delta brackets the target (linear), out-of-the-money side only
pub fn iv_at_delta(list: &[C], call: bool, target: f64, s: f64, t: f64) -> Option<f64> {
    let mut pts: Vec<(f64, f64)> = list
        .iter()
        .filter(|c| valid_iv(c) && (if call { c.strike >= s } else { c.strike <= s }) && (c.bid > 0.0 || c.oi > 0.0))
        .filter_map(|c| bs_delta(call, s, c.strike, t, c.iv.unwrap(), RATE).filter(|d| d.is_finite()).map(|d| (d, c.iv.unwrap())))
        .collect();
    pts.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
    if pts.is_empty() {
        return None;
    }
    for i in 1..pts.len() {
        let (a, b) = (pts[i - 1], pts[i]);
        if a.0 <= target && target <= b.0 {
            let fr = if b.0 == a.0 { 0.0 } else { (target - a.0) / (b.0 - a.0) };
            return Some(a.1 + fr * (b.1 - a.1));
        }
    }
    let mut near = pts[0];
    for q in &pts[1..] {
        if (q.0 - target).abs() < (near.0 - target).abs() {
            near = *q;
        }
    }
    if (near.0 - target).abs() <= 0.1 { Some(near.1) } else { None }
}

fn opt(v: Option<f64>) -> Value {
    v.map_or(Value::Null, jsjson::num)
}

/// one expiry's numbers. chain: {calls, puts} as Yahoo gives them; S: underlying price (None = missing); expiry: epoch seconds.
pub fn expiry_levels(calls: &[C], puts: &[C], s: Option<f64>, expiry: &Value, now: f64) -> Result<Value, JsErr> {
    let exp_f = f(Some(expiry));
    let t = years_to(exp_f, now);
    let call_oi = calls.iter().fold(0.0, |a, c| a + c.oi);
    let put_oi = puts.iter().fold(0.0, |a, c| a + c.oi);
    let s_ = s.unwrap_or(f64::NAN);
    let mut atm_iv: Option<f64> = None;
    if s_ > 0.0 {
        let ks = unique(calls.iter().chain(puts.iter()).map(|c| c.strike));
        if !ks.is_empty() {
            let mut k = ks[0];
            for &q in &ks[1..] {
                if (q - s_).abs() < (k - s_).abs() {
                    k = q;
                }
            }
            let v: Vec<f64> = [calls.iter().find(|c| same(c.strike, k)), puts.iter().find(|c| same(c.strike, k))].into_iter().flatten().filter(|c| valid_iv(c)).map(|c| c.iv.unwrap()).collect();
            if !v.is_empty() {
                atm_iv = Some(v.iter().fold(0.0, |a, b| a + b) / v.len() as f64);
            }
        }
    }
    let c25 = if s_ > 0.0 { iv_at_delta(calls, true, 0.25, s_, t) } else { None };
    let p25 = if s_ > 0.0 { iv_at_delta(puts, false, -0.25, s_, t) } else { None };
    let mut strikes: Vec<f64> = unique(calls.iter().chain(puts.iter()).map(|c| c.strike)).into_iter().filter(|s| s.is_finite()).collect();
    strikes.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let rows: Vec<Value> = strikes
        .iter()
        .map(|&k| {
            let c = calls.iter().find(|x| same(x.strike, k));
            let p = puts.iter().find(|x| same(x.strike, k));
            let ivv = |c: Option<&C>| c.filter(|c| valid_iv(c)).map_or(Value::Null, |c| jsjson::num(c.iv.unwrap()));
            json!([jsjson::num(k), jsjson::num(c.map_or(0.0, |c| c.oi)), jsjson::num(p.map_or(0.0, |c| c.oi)), ivv(c), ivv(p)])
        })
        .collect();
    let mut o = Map::new();
    o.insert("expiry".into(), expiry.clone());
    o.insert("date".into(), json!(iso(exp_f * 1000.0)?[..10].to_string()));
    o.insert("rows".into(), Value::Array(rows));
    o.insert("callWall".into(), wall_value(wall(calls)));
    o.insert("putWall".into(), wall_value(wall(puts)));
    o.insert("maxPain".into(), if call_oi + put_oi > 0.0 { opt(max_pain(calls, puts)) } else { Value::Null });
    o.insert("callOi".into(), jsjson::num(call_oi));
    o.insert("putOi".into(), jsjson::num(put_oi));
    o.insert("putCallRatio".into(), if call_oi > 0.0 { jsjson::num(put_oi / call_oi) } else { Value::Null });
    o.insert("atmIv".into(), opt(atm_iv.map(|a| a * 100.0)));
    o.insert("call25Iv".into(), opt(c25.map(|a| a * 100.0)));
    o.insert("put25Iv".into(), opt(p25.map(|a| a * 100.0)));
    o.insert("skew25".into(), match (c25, p25) {
        (Some(c), Some(p)) => jsjson::num((p - c) * 100.0),
        _ => Value::Null,
    });
    // 4.1.0: volume and premium traded (volume x price x 100). Buyer / seller initiated trades cannot be told apart, so call - put
    // premium is only an estimate of the net flow.
    let vol = |l: &[C]| l.iter().fold(0.0, |a, c| a + c.vol);
    let prem = |l: &[C]| l.iter().fold(0.0, |a, c| a + c.vol * c.px * 100.0);
    o.insert("callVol".into(), jsjson::num(vol(calls)));
    o.insert("putVol".into(), jsjson::num(vol(puts)));
    o.insert("callPremium".into(), jsjson::num(prem(calls)));
    o.insert("putPremium".into(), jsjson::num(prem(puts)));
    Ok(Value::Object(o))
}

// rows of an expiry: [strike, callOi, putOi, callIv, putIv]
struct Row {
    k: f64,
    c_oi: f64,
    p_oi: f64,
    c_iv: f64,
    p_iv: f64,
}
fn parse_rows(e: &Value) -> Vec<Row> {
    let Some(a) = jsjson::get(e, "rows").filter(|r| jsjson::truthy(Some(r))).and_then(|r| r.as_array()) else { return vec![] };
    a.iter()
        .map(|r| {
            let g = |i: usize| r.as_array().and_then(|x| x.get(i));
            Row { k: f(g(0)), c_oi: f(g(1)), p_oi: f(g(2)), c_iv: f(g(3)), p_iv: f(g(4)) }
        })
        .collect()
}

fn walls_of(rows: &[Row], s: f64, range: f64) -> (Option<(f64, f64)>, Option<(f64, f64)>) {
    let inside: Vec<&Row> = rows.iter().filter(|r| !(range > 0.0 && s > 0.0) || (r.k / s - 1.0).abs() * 100.0 <= range).collect();
    let mk = |sel: fn(&Row) -> f64| -> Vec<C> { inside.iter().map(|r| C { strike: r.k, oi: oi_of(Some(&jsjson::num(sel(r)))), iv: None, bid: f64::NAN, vol: 0.0, px: 0.0 }).collect() };
    (wall(&mk(|r| r.c_oi)), wall(&mk(|r| r.p_oi)))
}

fn sign(x: f64) -> f64 {
    if x.is_nan() { f64::NAN } else if x > 0.0 { 1.0 } else if x < 0.0 { -1.0 } else { 0.0 }
}

/// the profile drawn right of the last bar: OI and GEX per strike, summed over the chosen expiries, strikes within ±range %.
pub fn gex_profile(expiries: &[Value], s: f64, range: f64, now: f64) -> Value {
    if !(s > 0.0) || expiries.is_empty() {
        return Value::Null;
    }
    let span = (if range > 0.0 { range } else { 20.0 }) / 100.0;
    struct K {
        k: f64,
        oi: f64,
        iv: f64,
        t: f64,
        sign: f64,
    }
    let mut contracts: Vec<K> = vec![];
    let parsed: Vec<(f64, Vec<Row>)> = expiries.iter().map(|e| (f(jsjson::get(e, "expiry")), parse_rows(e))).collect();
    for (e, (exp, rows)) in expiries.iter().zip(&parsed) {
        let t = years_to(*exp, now);
        let atm_iv = f(jsjson::get(e, "atmIv"));
        let atm = if atm_iv > 0.0 { Some(atm_iv / 100.0) } else { None };
        let falsy = |x: f64| x == 0.0 || x.is_nan();
        for r in rows {
            let civ = if falsy(r.c_iv) { None } else { Some(r.c_iv) }.or(atm);
            if r.c_oi > 0.0 {
                if let Some(iv) = civ {
                    contracts.push(K { k: r.k, oi: r.c_oi, iv, t, sign: 1.0 });
                }
            }
            let piv = if falsy(r.p_iv) { None } else { Some(r.p_iv) }.or(atm);
            if r.p_oi > 0.0 {
                if let Some(iv) = piv {
                    contracts.push(K { k: r.k, oi: r.p_oi, iv, t, sign: -1.0 });
                }
            }
        }
    }
    let gex_at = |x: f64, c: &K| bs_gamma(x, c.k, c.t, c.iv, RATE) * c.oi * 100.0 * x * x * 0.01 * c.sign;
    // by strike, in first-seen order like a JS Map
    struct B {
        strike: f64,
        call_oi: f64,
        put_oi: f64,
        call_gex: f64,
        put_gex: f64,
    }
    let mut by: Vec<B> = vec![];
    for (_, rows) in &parsed {
        for r in rows {
            if (r.k / s - 1.0).abs() > span {
                continue;
            }
            let idx = by.iter().position(|b| b.strike == r.k || (b.strike.is_nan() && r.k.is_nan()));
            let b = match idx {
                Some(i) => &mut by[i],
                None => {
                    by.push(B { strike: r.k, call_oi: 0.0, put_oi: 0.0, call_gex: 0.0, put_gex: 0.0 });
                    by.last_mut().unwrap()
                }
            };
            b.call_oi += r.c_oi;
            b.put_oi += r.p_oi;
        }
    }
    let mut total = 0.0;
    for c in &contracts {
        let g = gex_at(s, c);
        total += g;
        if let Some(b) = by.iter_mut().find(|b| b.strike == c.k) {
            if c.sign > 0.0 { b.call_gex += g } else { b.put_gex += g }
        }
    }
    by.sort_by(|a, b| (a.strike - b.strike).partial_cmp(&0.0).unwrap_or(std::cmp::Ordering::Equal));
    let rows: Vec<(f64, f64, f64, f64, f64, f64)> = by.iter().map(|r| (r.strike, r.call_oi, r.put_oi, r.call_gex, r.put_gex, r.call_gex + r.put_gex)).collect();
    // flip: grid of 161 prices; the sign change nearest the current price, interpolated (positive prices only)
    let n = 160usize;
    let lo = (1.0 - span).max(0.02);
    let hi = 1.0 + span;
    let (mut xs, mut ys) = (vec![], vec![]);
    for i in 0..=n {
        let x = s * (lo + (hi - lo) * i as f64 / n as f64);
        xs.push(x);
        ys.push(contracts.iter().fold(0.0, |a, c| a + gex_at(x, c)));
    }
    let mut flip: Option<f64> = None;
    if ys.iter().any(|y| *y != 0.0) {
        for i in 1..=n {
            if ys[i - 1] == 0.0 || sign(ys[i - 1]) != sign(ys[i]) {
                let d = ys[i - 1] - ys[i];
                let x = xs[i - 1] + (xs[i] - xs[i - 1]) * (ys[i - 1] / (if d == 0.0 || d.is_nan() { 1.0 } else { d }));
                if flip.map_or(true, |fl| (x - s).abs() < (fl - s).abs()) {
                    flip = Some(x);
                }
            }
        }
    }
    let top = |get: fn(&(f64, f64, f64, f64, f64, f64)) -> f64, better: fn(f64, f64) -> bool| -> Option<usize> {
        let mut b: Option<usize> = None;
        for (i, r) in rows.iter().enumerate() {
            if b.map_or(true, |bi| better(get(r), get(&rows[bi]))) {
                b = Some(i);
            }
        }
        b
    };
    let oi_call = top(|r| r.1, |a, b| a > b);
    let oi_put = top(|r| r.2, |a, b| a > b);
    let gex_call = top(|r| r.5, |a, b| a > b);
    let gex_put = top(|r| r.5, |a, b| a < b);
    let pick = |i: Option<usize>, val: fn(&(f64, f64, f64, f64, f64, f64)) -> f64, pos: bool| -> Value {
        match i.map(|i| &rows[i]) {
            Some(r) if (if pos { val(r) > 0.0 } else { val(r) < 0.0 }) => jsjson::num(r.0),
            _ => Value::Null,
        }
    };
    json!({
        "rows": rows.iter().map(|r| json!({"strike": jsjson::num(r.0), "callOi": jsjson::num(r.1), "putOi": jsjson::num(r.2), "callGex": jsjson::num(r.3), "putGex": jsjson::num(r.4), "gex": jsjson::num(r.5)})).collect::<Vec<_>>(),
        "totalGex": jsjson::num(total), "flip": opt(flip),
        "oiCallWall": pick(oi_call, |r| r.1, true), "oiPutWall": pick(oi_put, |r| r.2, true),
        "gexCallWall": pick(gex_call, |r| r.5, true), "gexPutWall": pick(gex_put, |r| r.5, false)
    })
}

/// a monthly expiry: the third Friday (day 15..21), or the Thursday before when that Friday is a holiday
pub fn is_monthly(e: f64) -> bool {
    let (_, _, day, dow) = ymd_dow(e * 1000.0);
    (dow == 5 && (15..=21).contains(&day)) || (dow == 4 && (14..=20).contains(&day))
}

/// every expiry the mode allows, nearest first (all future ones, or one monthly per month)
pub fn expiry_candidates(dates: &[f64], monthly: bool, now: f64) -> Vec<f64> {
    let today = (now / DAY).floor() * DAY / 1000.0;
    let mut future: Vec<f64> = dates.iter().copied().filter(|e| *e >= today).collect();
    future.sort_by(|a, b| a.partial_cmp(b).unwrap());
    if monthly {
        let mut out: Vec<f64> = vec![];
        for e in future {
            if is_monthly(e) && !out.iter().any(|x| (x - e).abs() < 20.0 * 86400.0) {
                out.push(e);
            }
        }
        return out;
    }
    future
}

/// an expiry whose OI can be used: at least 10 % of its contracts within ±20 % of the price carry OI
pub fn has_usable_oi(calls: &[C], puts: &[C], s: f64) -> bool {
    let near: Vec<&C> = calls.iter().chain(puts.iter()).filter(|c| c.strike.is_finite() && (!(s > 0.0) || (c.strike / s - 1.0).abs() <= 0.2)).collect();
    !near.is_empty() && near.iter().filter(|c| c.oi > 0.0).count() as f64 / near.len() as f64 >= 0.1
}

/// the range actually used: the user's ±range %, widened until it holds `min` strikes with OI (when the chain has that many)
pub fn effective_range(expiries: &[Value], s: f64, range: f64, min: f64) -> f64 {
    if !(range > 0.0) || !(s > 0.0) {
        return range;
    }
    let mut ks: Vec<f64> = vec![];
    for e in expiries {
        for r in parse_rows(e) {
            if r.k > 0.0 && (r.c_oi > 0.0 || r.p_oi > 0.0) && !ks.contains(&r.k) {
                ks.push(r.k);
            }
        }
    }
    let mut d: Vec<f64> = ks.iter().map(|k| (k / s - 1.0).abs() * 100.0).collect();
    d.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let m = min.min(d.len() as f64);
    if d.is_empty() || d.iter().filter(|x| **x <= range).count() as f64 >= m {
        return range;
    }
    range.max((d[m as usize - 1] * 10.0 + 1e-6).ceil() / 10.0)
}

// ---- Yahoo names and Nasdaq
fn kr(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 6 && b[0].is_ascii_digit() && b[1..].iter().all(|c| c.is_ascii_digit() || c.is_ascii_uppercase())
}
fn us(s: &str) -> bool {
    let b = s.as_bytes();
    (1..=10).contains(&b.len()) && b[0].is_ascii_uppercase() && b[1..].iter().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == b'.' || *c == b'-')
}
fn alnum_upper(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
}
/// the Yahoo name for an options chain, or None (Korean codes, coins)
pub fn options_symbol(symbol: &str) -> Option<String> {
    let s = jsjson::trim(symbol).to_uppercase();
    if s.is_empty() {
        return None;
    }
    match s.as_str() {
        "SPX" | "^SPX" => return Some("^SPX".into()),
        "NDX" | "^NDX" => return Some("^NDX".into()),
        "RUT" | "^RUT" => return Some("^RUT".into()),
        "VIX" | "^VIX" => return Some("^VIX".into()),
        "XSP" => return Some("^XSP".into()),
        _ => {}
    }
    let crypto = s.strip_prefix("KRW-").map_or(false, alnum_upper) || s.strip_suffix("USDT").map_or(false, alnum_upper);
    if kr(&s) || crypto {
        return None;
    }
    if us(&s) {
        return Some(s.replace('.', "-"));
    }
    None
}
pub fn nasdaq_symbol(ys: &str) -> String {
    ys.strip_prefix('^').unwrap_or(ys).replace('-', ".")
}
fn nasdaq_class(quote_type: Option<&Value>) -> &'static str {
    match quote_type {
        Some(Value::String(s)) if s == "ETF" => "etf",
        Some(Value::String(s)) if s == "INDEX" => "index",
        _ => "stocks",
    }
}
/// Number(String(v ?? '').replace(/,/g, '')) when finite, else 0
fn num(v: Option<&Value>) -> f64 {
    let s = match v {
        None | Some(Value::Null) => String::new(),
        Some(x) => jsjson::to_js_string(x),
    };
    let n = jsjson::to_number(Some(&Value::String(s.replace(',', ""))));
    if n.is_finite() { n } else { 0.0 }
}

/// Nasdaq rows -> (calls, puts) like Yahoo's. IV per strike: from Nasdaq's bid / ask mid on the out-of-the-money side when both
/// are quoted, else Yahoo's IV for the same strike (`yahoo` = the Yahoo chain's raw calls / puts, may be absent).
pub fn chain_from_nasdaq(rows: &[Value], yahoo_calls: Option<&Value>, yahoo_puts: Option<&Value>, s: f64, t: f64) -> (Vec<Value>, Vec<Value>) {
    let yiv = |list: Option<&Value>, k: f64| -> Option<Value> {
        // list?.find(c => c.strike === k)?.impliedVolatility
        list.and_then(|l| l.as_array()).and_then(|a| a.iter().find(|c| matches!(jsjson::get(c, "strike"), Some(Value::Number(n)) if n.as_f64() == Some(k)))).and_then(|c| jsjson::get(c, "impliedVolatility").cloned())
    };
    let own = |call: bool, b: f64, a: f64, k: f64| -> Option<f64> {
        if !(b > 0.0 && a >= b) || !(s > 0.0 && t > 0.0) {
            return None;
        }
        if if call { k < s } else { k > s } {
            return None;
        }
        implied_vol(call, (b + a) / 2.0, s, k, t, RATE).filter(|v| *v >= 0.01 && *v <= 5.0)
    };
    let (mut calls, mut puts) = (vec![], vec![]);
    for r in rows {
        let k = num(jsjson::get(r, "strike"));
        if !(k > 0.0) {
            continue;
        }
        let (cb, ca, pb, pa) = (num(jsjson::get(r, "c_Bid")), num(jsjson::get(r, "c_Ask")), num(jsjson::get(r, "p_Bid")), num(jsjson::get(r, "p_Ask")));
        let iv_k = own(true, cb, ca, k).or_else(|| own(false, pb, pa, k));
        let mk = |oi: &str, vol: &str, b: f64, a: f64, list: Option<&Value>| {
            let mut o = Map::new();
            o.insert("strike".into(), jsjson::num(k));
            o.insert("openInterest".into(), jsjson::num(num(jsjson::get(r, oi))));
            o.insert("volume".into(), jsjson::num(num(jsjson::get(r, vol))));
            o.insert("bid".into(), jsjson::num(b));
            o.insert("ask".into(), jsjson::num(a));
            // `ivK ?? yiv(...)`: an undefined Yahoo IV leaves the key out
            match iv_k.map(jsjson::num).or_else(|| yiv(list, k)) {
                Some(v) => {
                    o.insert("impliedVolatility".into(), v);
                }
                None => {}
            }
            Value::Object(o)
        };
        calls.push(mk("c_Openinterest", "c_Volume", cb, ca, yahoo_calls));
        puts.push(mk("p_Openinterest", "p_Volume", pb, pa, yahoo_puts));
    }
    (calls, puts)
}

// ---- the service
const NASDAQ_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130 Safari/537.36";

async fn nasdaq_get(url: &str) -> Result<Value, JsErr> {
    fetch_json(url, &[("User-Agent", NASDAQ_UA), ("Accept", "application/json")], 15000).await
}

#[derive(Clone)]
struct Opts {
    monthly: bool,
    count: usize,
    range: f64,
}
fn clean_opts(o: &Value) -> Opts {
    let count = {
        let r = js_round(f(jsjson::get(o, "count")));
        let r = if r.is_nan() || r == 0.0 { 2.0 } else { r };
        r.min(4.0).max(1.0)
    };
    let range_raw = f(jsjson::get(o, "range"));
    let range = (if range_raw.is_finite() { range_raw } else { 10.0 }).min(100.0).max(0.0);
    Opts { monthly: jsjson::is_str(jsjson::get(o, "mode"), "monthly"), count: count as usize, range }
}

pub struct OptionsChain {
    cache_dir: Option<PathBuf>,
    nasdaq: bool,
    memory: Mutex<HashMap<String, Value>>,
    misses: Mutex<HashMap<String, (f64, JsErr)>>,
    flight: Flight<Result<Value, JsErr>>,
}

fn arr(v: Option<&Value>) -> Vec<Value> {
    v.and_then(|a| a.as_array()).cloned().unwrap_or_default()
}
fn first_result(j: &Value) -> Option<&Value> {
    jsjson::get(j, "optionChain").and_then(|c| jsjson::get(c, "result")).and_then(|r| r.as_array()).and_then(|a| a.first())
}

impl OptionsChain {
    pub fn new(cache_dir: Option<PathBuf>, nasdaq: bool) -> Self {
        OptionsChain { cache_dir, nasdaq, memory: Mutex::new(HashMap::new()), misses: Mutex::new(HashMap::new()), flight: Flight::new() }
    }
    fn file(&self, k: &str) -> Option<PathBuf> {
        let dir = self.cache_dir.as_ref()?;
        let name: String = k.chars().map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' { c } else { '_' }).collect();
        Some(dir.join(format!("options-{name}.json")))
    }
    fn read_disk(&self, k: &str) -> Option<Value> {
        let j = jsjson::read_json(&self.file(k)?)?;
        jsjson::get(&j, "expiries").map_or(false, |e| e.is_array()).then_some(j)
    }
    fn write_disk(&self, k: &str, e: &Value) {
        if let (Some(file), Some(dir)) = (self.file(k), &self.cache_dir) {
            let _ = std::fs::create_dir_all(dir);
            let _ = std::fs::write(file, util::stringify(e));
        }
    }

    async fn download(ys: &str, o: &Opts, nasdaq_on: bool, now: f64) -> Result<Value, JsErr> {
        let base = "https://query2.finance.yahoo.com/v7/finance/options/";
        let first = crate::yahoo_auth::get_json(&format!("{base}{}", enc(ys))).await.map_err(|e| JsErr { message: e.message, code: e.code, status: e.status })?;
        let res = first_result(&first);
        let dates: Vec<Value> = res.map(|r| arr(jsjson::get(r, "expirationDates"))).unwrap_or_default();
        let Some(res) = res.filter(|_| !dates.is_empty()) else {
            return Err(JsErr::with(format!("No options chain for {ys}"), "nochain", 404));
        };
        let q = jsjson::get(res, "quote").filter(|q| jsjson::truthy(Some(q)));
        let qn = |k: &str| q.and_then(|q| jsjson::get(q, k));
        let sp = {
            let a = f(qn("regularMarketPrice"));
            let b = f(qn("postMarketPrice"));
            if !(a.is_nan() || a == 0.0) { Some(a) } else if !(b.is_nan() || b == 0.0) { Some(b) } else { None }
        };
        let s = sp.unwrap_or(f64::NAN);
        let nums: Vec<f64> = dates.iter().map(|d| f(Some(d))).collect();
        let cands = expiry_candidates(&nums, o.monthly, now);
        let (mut expiries, mut skipped): (Vec<Value>, Vec<Value>) = (vec![], vec![]);
        let mut seen = 0;
        let mut nasdaq_off = !nasdaq_on;
        let options = arr(jsjson::get(res, "options"));
        for e in cands {
            if expiries.len() >= o.count || seen >= SCAN_MAX {
                break;
            }
            seen += 1;
            let mut ob: Option<Value> = options.iter().find(|x| matches!(jsjson::get(x, "expirationDate"), Some(Value::Number(n)) if n.as_f64() == Some(e))).cloned();
            if ob.is_none() {
                ob = match crate::yahoo_auth::get_json(&format!("{base}{}?date={}", enc(ys), util::num_to_string(e))).await {
                    Ok(j) => first_result(&j).and_then(|r| jsjson::get(r, "options")).and_then(|o| o.as_array()).and_then(|a| a.first()).cloned(),
                    Err(_) => None,
                };
            }
            let ev = jsjson::num(e);
            let src = |s: &'static str| {
                move |mut v: Value| {
                    v.as_object_mut().unwrap().insert("source".into(), json!(s));
                    v
                }
            };
            if let Some(o_) = ob.as_ref().filter(|o| jsjson::truthy(Some(o))) {
                let (calls, puts) = (parse_list(jsjson::get(o_, "calls")), parse_list(jsjson::get(o_, "puts")));
                if has_usable_oi(&calls, &puts, s) {
                    expiries.push(src("Yahoo")(expiry_levels(&calls, &puts, sp, &ev, now)?));
                    continue;
                }
            }
            // Nasdaq: per expiry when Yahoo's OI is not usable
            let mut rows: Option<Vec<Value>> = None;
            if !nasdaq_off {
                let d = iso(e * 1000.0)?[..10].to_string();
                let url = format!(
                    "https://api.nasdaq.com/api/quote/{}/option-chain?assetclass={}&fromdate={d}&todate={d}&money=all&type=all&limit=2000",
                    enc(&nasdaq_symbol(ys)),
                    nasdaq_class(qn("quoteType"))
                );
                match nasdaq_get(&url).await {
                    Ok(j) => {
                        let table_rows = jsjson::get(&j, "data").and_then(|d| jsjson::get(d, "table")).and_then(|t| jsjson::get(t, "rows"));
                        match table_rows {
                            Some(Value::Array(a)) => rows = Some(a.iter().filter(|r| r.is_object() && jsjson::truthy(jsjson::get(r, "strike"))).cloned().collect()),
                            _ => {
                                // symbol unknown there: stop asking
                                if jsjson::get(&j, "status").and_then(|s| jsjson::get(s, "bCodeMessage")).map_or(false, |m| jsjson::truthy(Some(m))) {
                                    nasdaq_off = true;
                                }
                            }
                        }
                    }
                    Err(_) => nasdaq_off = true,
                }
            }
            if let Some(rows) = rows {
                let yc = ob.as_ref().and_then(|o| jsjson::get(o, "calls"));
                let yp = ob.as_ref().and_then(|o| jsjson::get(o, "puts"));
                let (nc, np) = chain_from_nasdaq(&rows, yc, yp, s, years_to(e, now));
                let (calls, puts) = (parse_list(Some(&Value::Array(nc))), parse_list(Some(&Value::Array(np))));
                if has_usable_oi(&calls, &puts, s) {
                    expiries.push(src("Nasdaq")(expiry_levels(&calls, &puts, sp, &ev, now)?));
                    continue;
                }
            }
            skipped.push(json!(iso(e * 1000.0)?[..10].to_string()));
        }
        if expiries.is_empty() {
            if !skipped.is_empty() {
                return Err(JsErr::with(format!("No open interest for {ys} right now (Yahoo and Nasdaq)"), "nooi", 0));
            }
            return Err(JsErr::with(format!("No options chain for {ys}"), "nochain", 404));
        }
        let mut sources: Vec<Value> = vec![];
        for e in &expiries {
            let s = jsjson::get(e, "source").cloned().unwrap();
            if !sources.contains(&s) {
                sources.push(s);
            }
        }
        let currency = match qn("currency") {
            Some(c) if jsjson::truthy(Some(c)) => c.clone(),
            _ => json!("USD"),
        };
        Ok(json!({"at": jsjson::num(now), "yahoo": ys, "price": opt(sp), "currency": currency, "expirations": dates.len(), "expiries": expiries, "skipped": skipped, "sources": sources}))
    }

    fn out(&self, s: &str, e: &Value, stale: bool, o: &Opts, now: f64) -> Result<Value, JsErr> {
        let exps = arr(jsjson::get(e, "expiries"));
        let price = f(jsjson::get(e, "price"));
        let used = effective_range(&exps, price, o.range, MIN_STRIKES);
        let mut m = Map::new();
        m.insert("symbol".into(), json!(s));
        if let Value::Object(em) = e {
            for (k, v) in em {
                m.insert(k.clone(), v.clone());
            }
        }
        let new_exps: Vec<Value> = exps
            .iter()
            .map(|x| {
                let rows = parse_rows(x);
                let (cw, pw) = walls_of(&rows, price, used);
                let mut xm = Map::new();
                if let Value::Object(src) = x {
                    for (k, v) in src {
                        if k != "rows" {
                            xm.insert(k.clone(), v.clone());
                        }
                    }
                }
                xm.insert("callWall".into(), wall_value(cw));
                xm.insert("putWall".into(), wall_value(pw));
                Value::Object(xm)
            })
            .collect();
        m.insert("expiries".into(), Value::Array(new_exps));
        m.insert("profile".into(), gex_profile(&exps, price, used, now));
        m.insert("fetchedAt".into(), json!(iso(f(jsjson::get(e, "at")))?));
        m.insert("stale".into(), json!(stale));
        m.insert("mode".into(), json!(if o.monthly { "monthly" } else { "nearest" }));
        m.insert("count".into(), json!(o.count));
        m.insert("range".into(), jsjson::num(o.range));
        m.insert("rangeUsed".into(), jsjson::num(used));
        Ok(Value::Object(m))
    }

    pub async fn get(&self, symbol: &str, options: &Value, now: f64) -> Result<Value, JsErr> {
        let s = jsjson::trim(symbol).to_uppercase();
        if s.is_empty() {
            return Err(JsErr::new("No symbol"));
        }
        let Some(ys) = options_symbol(&s) else {
            return Err(JsErr { message: format!("Options data is only available for US symbols ({s})"), code: Some("unsupported".into()), status: None });
        };
        let o = clean_opts(options);
        // range only filters the walls, so it is not part of the key
        let key = format!("v5-{ys}-{}{}", if o.monthly { "monthly" } else { "nearest" }, o.count);
        let mut hit = self.memory.lock().unwrap().get(&key).cloned();
        if hit.is_none() {
            hit = self.read_disk(&key);
        }
        if let Some(h) = &hit {
            self.memory.lock().unwrap().insert(key.clone(), h.clone());
            let at = f(jsjson::get(h, "at"));
            let last_close = ((now - CLOSE_UTC) / DAY).floor() * DAY + CLOSE_UTC;
            if now - at < fresh_for(now) && at >= last_close {
                return self.out(&s, h, false, &o, now);
            }
        }
        let miss = self.misses.lock().unwrap().get(&key).cloned();
        if let Some((at, err)) = miss {
            if now - at < MISS_FOR {
                return match hit {
                    Some(h) => self.out(&s, &h, true, &o, now),
                    None => Err(err),
                };
            }
        }
        let (ys2, o2, nas) = (ys.clone(), o.clone(), self.nasdaq);
        match self.flight.run(&key, async move { Self::download(&ys2, &o2, nas, now).await }).await {
            Ok(e) => {
                self.memory.lock().unwrap().insert(key.clone(), e.clone());
                self.misses.lock().unwrap().remove(&key);
                self.write_disk(&key, &e);
                self.out(&s, &e, false, &o, now)
            }
            Err(err) => {
                self.misses.lock().unwrap().insert(key.clone(), (now, err.clone()));
                match hit {
                    Some(h) => self.out(&s, &h, true, &o, now),
                    None => Err(err),
                }
            }
        }
    }
}

// ---- entry points of the exported pure functions (JSON in, JSON out; the proxy parses)
pub fn text(v: &Value) -> String {
    util::stringify(v)
}
pub fn fn_expiry_levels(chain: &Value, s: Option<f64>, expiry: &Value, now: f64) -> Result<Value, JsErr> {
    let calls = parse_list(jsjson::get(chain, "calls"));
    let puts = parse_list(jsjson::get(chain, "puts"));
    expiry_levels(&calls, &puts, s, expiry, now)
}
pub fn fn_walls_of(rows: &Value, s: f64, range: f64) -> Value {
    let rs: Vec<Row> = arr(Some(rows))
        .iter()
        .map(|r| {
            let g = |i: usize| r.as_array().and_then(|x| x.get(i));
            Row { k: f(g(0)), c_oi: f(g(1)), p_oi: f(g(2)), c_iv: 0.0, p_iv: 0.0 }
        })
        .collect();
    let (c, p) = walls_of(&rs, s, range);
    json!({"callWall": wall_value(c), "putWall": wall_value(p)})
}
pub fn fn_gex_profile(expiries: &Value, s: f64, range: f64, now: f64) -> Value {
    gex_profile(&arr(Some(expiries)), s, range, now)
}
pub fn fn_effective_range(expiries: &Value, s: f64, range: f64, min: f64) -> f64 {
    effective_range(&arr(Some(expiries)), s, range, min)
}
pub fn fn_has_usable_oi(chain: &Value, s: f64) -> bool {
    has_usable_oi(&parse_list(jsjson::get(chain, "calls")), &parse_list(jsjson::get(chain, "puts")), s)
}
pub fn fn_max_pain(chain: &Value) -> Value {
    opt(max_pain(&parse_list(jsjson::get(chain, "calls")), &parse_list(jsjson::get(chain, "puts"))))
}
pub fn fn_iv_at_delta(list: &Value, call: bool, target: f64, s: f64, t: f64) -> Value {
    opt(iv_at_delta(&parse_list(Some(list)), call, target, s, t))
}
pub fn fn_candidates(dates: &Value, monthly: bool, now: f64) -> Vec<f64> {
    expiry_candidates(&arr(Some(dates)).iter().map(|d| f(Some(d))).collect::<Vec<_>>(), monthly, now)
}
pub fn fn_chain_from_nasdaq(rows: &Value, yahoo: &Value, s: f64, t: f64) -> Value {
    let (c, p) = chain_from_nasdaq(&arr(Some(rows)), jsjson::get(yahoo, "calls"), jsjson::get(yahoo, "puts"), s, t);
    json!({"calls": c, "puts": p})
}
pub fn fn_clean_count(count: &Value) -> usize {
    clean_opts(&json!({ "count": count })).count
}
