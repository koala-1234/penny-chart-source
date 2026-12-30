//! Port of the counting of breadth-universe.cjs: from the stored daily bars of every universe member to advancing /
//! declining / unchanged counts, 52-week new highs / lows and SPY's close per session, plus the partial-day cut and the
//! data-coverage report. `Counter` is fed one stock at a time so the proxy keeps the original yielding between symbols
//! (the reads share the I/O threads with the chart). Reading the bars (injected readDaily), the weekly rebuild rules and the
//! cache file stay in the proxy. Needs the `jiff` crate (feature history_store) for the New York trading day.
use anyhow::Result;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};

#[path = "prefs_jsjson.rs"]
mod js;
#[path = "market_data_port.rs"]
mod market;
#[path = "stage2_util.rs"]
mod util;

const YEAR: usize = 252;
const MIN_ISSUES: u32 = 50;

/// one row per day: (day, close, high, low), oldest first
pub type Rows = Vec<(String, f64, f64, f64)>;

/// closes(): stored candles -> rows. A missing high / low falls back to the close.
pub fn closes(list: &Value) -> Rows {
    let mut m: BTreeMap<String, (f64, f64, f64)> = BTreeMap::new();
    let items: &[Value] = match list {
        Value::Array(a) => a,
        _ => match js::get(list, "candles") {
            Some(Value::Array(a)) => a,
            _ => &[],
        },
    };
    for c in items {
        let Some(Value::String(ts)) = js::get(c, "timestamp") else { continue };
        let ms = util::parse_date(ts);
        let pick = |a: &str, b: &str| js::get(c, a).filter(|v| !v.is_null()).or_else(|| js::get(c, b));
        let close = js::to_number(pick("closePrice", "close"));
        if !ms.is_finite() || !(close > 0.0) {
            continue;
        }
        let mut high = js::to_number(pick("highPrice", "high"));
        let mut low = js::to_number(pick("lowPrice", "low"));
        if !(high > 0.0) {
            high = close;
        }
        if !(low > 0.0) {
            low = close;
        }
        let Some(day) = market::candle_day(ts, ms, "US") else { return Vec::new() };
        m.insert(day, (close, f64::max(high, close), f64::min(low, close)));
    }
    m.into_iter().map(|(d, (c, h, l))| (d, c, h, l)).collect()
}

pub struct Counter {
    spy: HashMap<String, f64>,
    spy_last_day: Option<String>,
    cal: Vec<String>,
    prev: HashMap<String, Option<String>>,
    adv: HashMap<String, u32>,
    dec: HashMap<String, u32>,
    unch: HashMap<String, u32>,
    nh: HashMap<String, u32>,
    nl: HashMap<String, u32>,
    hl: HashMap<String, u32>,
    missing: Vec<String>,
    ends: Vec<(String, String)>,
    read: usize,
}

fn bump(m: &mut HashMap<String, u32>, d: &str) {
    *m.entry(d.to_string()).or_insert(0) += 1;
}

impl Counter {
    /// `spy`: SPY's stored candles (the trading calendar), `from_day`: only sessions from this day are counted.
    pub fn new(spy: &Value, from_day: Option<&str>) -> Counter {
        let rows = closes(spy);
        let cal: Vec<String> = rows.iter().map(|r| r.0.clone()).filter(|d| from_day.map_or(true, |f| d.as_str() >= f)).collect();
        let prev = cal.iter().enumerate().map(|(i, d)| (d.clone(), if i > 0 { Some(cal[i - 1].clone()) } else { None })).collect();
        Counter {
            spy: rows.iter().map(|r| (r.0.clone(), r.1)).collect(),
            spy_last_day: rows.last().map(|r| r.0.clone()),
            cal,
            prev,
            adv: HashMap::new(),
            dec: HashMap::new(),
            unch: HashMap::new(),
            nh: HashMap::new(),
            nl: HashMap::new(),
            hl: HashMap::new(),
            missing: Vec::new(),
            ends: Vec::new(),
            read: 0,
        }
    }

    /// One member's stored bars (an empty / unreadable list counts as missing).
    pub fn add(&mut self, symbol: &str, candles: &Value) {
        let rows = closes(candles);
        if rows.is_empty() {
            self.missing.push(symbol.to_string());
            return;
        }
        self.read += 1;
        self.ends.push((symbol.to_string(), rows[rows.len() - 1].0.clone()));
        // rolling 252-session highest high / lowest low with monotonic deques (indices into rows)
        let (mut hq, mut lq): (Vec<usize>, Vec<usize>) = (Vec::new(), Vec::new());
        let (mut hh, mut lh) = (0usize, 0usize);
        for i in 0..rows.len() {
            let (d, c, h, l) = (&rows[i].0, rows[i].1, rows[i].2, rows[i].3);
            while hq.len() > hh && rows[*hq.last().unwrap()].2 <= h {
                hq.pop();
            }
            hq.push(i);
            while (hq[hh] as i64) <= i as i64 - YEAR as i64 {
                hh += 1;
            }
            while lq.len() > lh && rows[*lq.last().unwrap()].3 >= l {
                lq.pop();
            }
            lq.push(i);
            while (lq[lh] as i64) <= i as i64 - YEAR as i64 {
                lh += 1;
            }
            if i == 0 {
                continue;
            }
            match self.prev.get(d) {
                Some(Some(p)) if *p == rows[i - 1].0 => {}
                _ => continue,
            }
            let pc = rows[i - 1].1;
            if c > pc { bump(&mut self.adv, d) } else if c < pc { bump(&mut self.dec, d) } else { bump(&mut self.unch, d) }
            if i >= YEAR {
                bump(&mut self.hl, d);
                if rows[hq[hh]].2 <= h {
                    bump(&mut self.nh, d);
                }
                if rows[lq[lh]].3 >= l {
                    bump(&mut self.nl, d);
                }
            }
        }
    }

    /// {days: [[day, adv, dec, unch, new highs, new lows, SPY close]], members, read, coverage}
    pub fn finish(&mut self, members: usize) -> Value {
        let g = |m: &HashMap<String, u32>, d: &str| m.get(d).copied().unwrap_or(0);
        let mut days: Vec<(String, u32, u32, u32, Option<(u32, u32)>, Option<f64>)> = Vec::new();
        for d in &self.cal {
            if g(&self.adv, d) + g(&self.dec, d) < MIN_ISSUES {
                continue;
            }
            let hi = (g(&self.hl, d) >= MIN_ISSUES).then(|| (g(&self.nh, d), g(&self.nl, d)));
            days.push((d.clone(), g(&self.adv, d), g(&self.dec, d), g(&self.unch, d), hi, self.spy.get(d).copied()));
        }
        // a trailing day with under 80% of the usual count is only partly collected: leave it out until the bars are in
        let total = |x: &(String, u32, u32, u32, Option<(u32, u32)>, Option<f64>)| x.1 + x.2 + x.3;
        let mut partial: Option<(String, u32, u32)> = None;
        while days.len() > 20 {
            let mut t: Vec<u32> = days[days.len() - 21..days.len() - 1].iter().map(total).collect();
            t.sort();
            let usual = t[10];
            let last = days.last().unwrap();
            if total(last) as f64 >= usual as f64 * 0.8 {
                break;
            }
            if partial.is_none() {
                partial = Some((last.0.clone(), total(last), usual));
            }
            days.pop();
        }
        let last_day: Option<String> = days.last().map(|d| d.0.clone()).or_else(|| self.spy_last_day.clone());
        let mut stale: Vec<&(String, String)> = match &last_day {
            Some(ld) => self.ends.iter().filter(|e| e.1.as_str() < ld.as_str()).collect(),
            None => Vec::new(),
        };
        let current = self.ends.len() - stale.len();
        let mut missing = self.missing.clone();
        missing.sort();
        stale.sort_by(|a, b| a.1.cmp(&b.1));
        let coverage = json!({
            "members": members, "read": self.read, "current": current, "lastDay": last_day,
            "missing": missing.iter().take(20).collect::<Vec<_>>(), "missingCount": missing.len(),
            "stale": stale.iter().take(20).map(|e| json!([e.0, e.1])).collect::<Vec<_>>(), "staleCount": stale.len(),
            "partial": partial.map(|p| json!([p.0, p.1, p.2])).unwrap_or(Value::Null)
        });
        let day_rows: Vec<Value> = days
            .iter()
            .map(|x| json!([x.0, x.1, x.2, x.3, x.4.map(|h| json!(h.0)).unwrap_or(Value::Null), x.4.map(|h| json!(h.1)).unwrap_or(Value::Null), x.5.map(js::num).unwrap_or(Value::Null)]))
            .collect();
        json!({"days": day_rows, "members": members, "read": self.read, "coverage": coverage})
    }
}

pub fn closes_value(list: &Value) -> Value {
    Value::Array(closes(list).into_iter().map(|(d, c, h, l)| json!([d, js::num(c), js::num(h), js::num(l)])).collect())
}

pub fn to_text(v: &Value) -> String {
    js::stringify(v, 0)
}

pub fn parse(s: &str) -> Result<Value> {
    Ok(serde_json::from_str(s)?)
}
