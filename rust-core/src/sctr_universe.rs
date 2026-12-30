//! Port of the numeric part of sctr-universe.cjs together with renderer/sctr.mjs (the trend score the universe ranking
//! uses): stored candles / chart bars -> {time, close}, the raw multi-horizon score and its percentile among peers.
//! Same operations in the same order as the JS so the doubles come out identical. The universe walk, the day cache
//! and the IPC handler stay in the proxy (they call the injected `readDaily`).
use serde_json::{json, Value};

#[path = "prefs_jsjson.rs"]
mod js;
#[path = "stage2_util.rs"]
mod util;

pub const SCTR_MIN_BARS: usize = 250;
pub const SCTR_WINDOW: usize = 300;

fn field<'a>(b: &'a Value, k: &str) -> Option<&'a Value> {
    js::get(b, k).filter(|v| !v.is_null())
}

/// normalize(): stored candles ({timestamp, closePrice}) or chart bars ({time, close}) -> {time ms, close}, oldest first, unique times
pub fn normalize(list: &Value) -> Vec<(f64, f64)> {
    let mut out: Vec<(f64, f64)> = Vec::new();
    for b in list.as_array().map(|a| a.as_slice()).unwrap_or(&[]) {
        let close = js::to_number(field(b, "close").or_else(|| field(b, "closePrice")));
        let t = match field(b, "time") {
            Some(tv) => {
                let n = js::to_number(Some(tv));
                n * if n < 1e11 { 1000.0 } else { 1.0 }
            }
            None => match js::get(b, "timestamp") {
                Some(Value::String(s)) => util::parse_date(s),
                _ => f64::NAN,
            },
        };
        if close.is_finite() && close > 0.0 && t.is_finite() {
            out.push((t, close));
        }
    }
    out.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
    let mut keep: Vec<(f64, f64)> = Vec::with_capacity(out.len());
    for (i, b) in out.iter().enumerate() {
        if i == 0 || b.0 != out[i - 1].0 {
            keep.push(*b);
        }
    }
    keep
}

fn ema_series(values: &[f64], n: usize) -> Vec<Option<f64>> {
    let mut out = vec![None; values.len()];
    if values.len() < n {
        return out;
    }
    let nf = n as f64;
    let mut v = 0.0;
    for x in &values[..n] {
        v += x / nf;
    }
    out[n - 1] = Some(v);
    let k = 2.0 / (nf + 1.0);
    for i in n..values.len() {
        v += (values[i] - v) * k;
        out[i] = Some(v);
    }
    out
}

fn ema(values: &[f64], n: usize) -> Option<f64> {
    ema_series(values, n).last().copied().flatten()
}

fn rsi(c: &[f64], n: usize) -> Option<f64> {
    if c.len() <= n {
        return None;
    }
    let nf = n as f64;
    let (mut gain, mut loss) = (0.0, 0.0);
    for i in 1..=n {
        let d = c[i] - c[i - 1];
        gain += f64::max(d, 0.0) / nf;
        loss += f64::max(-d, 0.0) / nf;
    }
    for i in n + 1..c.len() {
        let d = c[i] - c[i - 1];
        gain = (gain * (nf - 1.0) + f64::max(d, 0.0)) / nf;
        loss = (loss * (nf - 1.0) + f64::max(-d, 0.0)) / nf;
    }
    Some(if loss != 0.0 { 100.0 - 100.0 / (1.0 + gain / loss) } else if gain != 0.0 { 100.0 } else { 50.0 })
}

fn roc(c: &[f64], n: usize) -> Option<f64> {
    (c.len() > n && c[c.len() - n - 1] > 0.0).then(|| (c[c.len() - 1] / c[c.len() - n - 1] - 1.0) * 100.0)
}

fn ppo_histogram(c: &[f64]) -> Vec<f64> {
    let (f, s) = (ema_series(c, 12), ema_series(c, 26));
    let mut ppo = Vec::new();
    for i in 0..c.len() {
        if let (Some(a), Some(b)) = (f[i], s[i]) {
            if b != 0.0 {
                ppo.push((a - b) / b * 100.0);
            }
        }
    }
    let sig = ema_series(&ppo, 9);
    ppo.iter().enumerate().filter_map(|(i, p)| sig[i].map(|s| p - s)).collect()
}

fn ppo_slope_part(h: &[f64]) -> Option<f64> {
    if h.len() < 4 {
        return None;
    }
    let slope = (h[h.len() - 1] - h[h.len() - 4]) / 3.0;
    Some(if slope > 1.0 { 5.0 } else if slope < -1.0 { 0.0 } else { (slope + 1.0) * 2.5 })
}

/// sctrRaw(): None when fewer than 250 valid closes or any part is not finite. `closes` are positive finite already.
pub fn sctr_raw(closes_all: &[f64]) -> Option<Value> {
    let closes = &closes_all[closes_all.len().saturating_sub(SCTR_WINDOW)..];
    if closes.len() < SCTR_MIN_BARS {
        return None;
    }
    let price = closes[closes.len() - 1];
    let (e200, e50) = (ema(closes, 200)?, ema(closes, 50)?);
    let hist = ppo_histogram(closes);
    let r = rsi(closes, 14)?;
    let above200 = (price / e200 - 1.0) * 100.0;
    let roc125 = roc(closes, 125)?;
    let above50 = (price / e50 - 1.0) * 100.0;
    let roc20 = roc(closes, 20)?;
    let slope = ppo_slope_part(&hist)?;
    if ![above200, roc125, above50, roc20, slope, r].iter().all(|x| x.is_finite()) {
        return None;
    }
    let long = above200 * 0.3 + roc125 * 0.3;
    let mid = above50 * 0.15 + roc20 * 0.15;
    let short = slope + r * 0.05;
    let raw = long + mid + short;
    Some(json!({"raw": js::num(raw), "parts": {"aboveEma200": js::num(above200), "roc125": js::num(roc125), "aboveEma50": js::num(above50), "roc20": js::num(roc20), "ppoSlope": js::num(slope), "rsi14": js::num(r), "long": js::num(long), "mid": js::num(mid), "short": js::num(short)}}))
}

/// {n: usable bars, last: newest time (ms) or null, score: {raw, parts} or null}
pub fn eval(list: &Value) -> Value {
    let bars = normalize(list);
    let closes: Vec<f64> = bars.iter().map(|b| b.1).collect();
    json!({"n": bars.len(), "last": bars.last().map(|b| js::num(b.0)).unwrap_or(Value::Null), "score": sctr_raw(&closes).unwrap_or(Value::Null)})
}

/// sctrPercentile(): tied peers count half; 0..99.9, None below 2 peers
pub fn percentile(raw: f64, peers: &[f64]) -> Option<f64> {
    let valid: Vec<f64> = peers.iter().cloned().filter(|v| v.is_finite()).collect();
    if !raw.is_finite() || valid.len() < 2 {
        return None;
    }
    let lower = valid.iter().filter(|v| **v < raw).count() as f64;
    let tied = f64::max(1.0, valid.iter().filter(|v| **v == raw).count() as f64);
    Some(util::js_round(999.0 * (lower + (tied - 1.0) / 2.0) / (valid.len() as f64 - 1.0)) / 10.0)
}

pub fn to_text(v: &Value) -> String {
    js::stringify(v, 0)
}

pub fn normalize_value(list: &Value) -> Value {
    Value::Array(normalize(list).into_iter().map(|(t, c)| json!({"time": js::num(t), "close": js::num(c)})).collect())
}
