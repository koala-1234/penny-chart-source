//! Port of `trade-journal.cjs`: the confirmed-execution store (`trade-journal-v1.json` = `{version:1,encrypted}` with the
//! records JSON sealed by safeStorage), `normalize`, `fromToss`, `hash`, `date`.
//! API keys and unmasked account numbers never enter this store (callers pass hashed account ids).
//!
//! Records are kept as JSON objects in JS key order; members the JS leaves `undefined` (e.g. `superseded` of a new
//! record) are the codec undefined marker, dropped by `stringify` exactly like JSON.stringify drops them, so the
//! change detection (`JSON.stringify({...old,updatedAt:undefined})!==JSON.stringify(next)`) and the file bytes match.
//! `Date.parse` / `toISOString` / `Intl.DateTimeFormat('en-CA', {timeZone})` are reimplemented for the shapes `stamp`
//! accepts (V8 rules: month 1-12, day 1-31 rolling over, hour 24 only as 24:00[:00], fractions truncated to ms,
//! offset hours 0-23); the day of an execution in Asia/Seoul / America/New_York comes from jiff's bundled tzdb.
//! Known differences: `list` sorts with a code-unit compare (JS `localeCompare`; same order for the ISO stamps the store
//! holds); strings cut by `slice` through a surrogate pair end in U+FFFD (Rust strings hold no lone surrogate).
use super::hub_common::{nullish, num, truthy};
use super::main_locale::l;
use super::sync_common::Secure;
use crate::jsutil::{js_string, len16};
use serde_json::{json, Map, Value};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

fn re(p: &'static str) -> regex::Regex {
    super::desk_services::re(p)
}
fn get<'a>(v: &'a Value, k: &str) -> Option<&'a Value> {
    super::desk_services::get(v, k)
}
fn slice16(s: &str, n: usize) -> String {
    penny_core::app_preferences::jsjson::slice_utf16(s, n)
}

/// `JSON.stringify(v)`: like `sec_common::stringify` (undefined members dropped, index keys first) but numbers printed
/// by `desk_services::num_str` (JS prints 1e-7 as "1e-7"; `jsutil::js_num` would give "0.0000001").
pub fn stringify(v: &Value) -> String {
    fn w(v: &Value, out: &mut String) {
        match v {
            Value::Number(n) if !(n.is_i64() || n.is_u64()) => {
                let f = n.as_f64().unwrap_or(f64::NAN);
                out.push_str(&if f.is_finite() { super::desk_services::num_str(f) } else { "null".into() });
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
                        w(x, out);
                    }
                }
                out.push(']');
            }
            Value::Object(m) => {
                let idx = |k: &str| -> Option<u32> { (k == "0" || !k.starts_with('0')).then(|| k.parse::<u32>().ok()).flatten().filter(|n| *n < u32::MAX) };
                let mut keys: Vec<(&String, &Value)> = m.iter().collect();
                keys.sort_by_key(|(k, _)| match idx(k) {
                    Some(n) => (0, n),
                    None => (1, 0),
                });
                out.push('{');
                let mut first = true;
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
                    w(x, out);
                }
                out.push('}');
            }
            other => out.push_str(&other.to_string()),
        }
    }
    let mut s = String::new();
    w(v, &mut s);
    s
}

/// `hash(v)`: sha256 hex of JSON.stringify(v)
pub fn hash(v: &Value) -> String {
    super::sync_common::sha256_hex(stringify(v).as_bytes())
}
/// `text(v)`: String(v ?? '').trim()
fn text(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(x) => super::desk_services::js_trim(&js_string(x)),
    }
}
/// `number(v)`: null for null/undefined/blank, the number when finite, else null
fn number(v: Option<&Value>) -> Option<f64> {
    if nullish(v) {
        return None;
    }
    let t = text(v);
    if t.is_empty() {
        return None;
    }
    let n = super::sec_common::js_number(&Value::String(t.replace(',', "")));
    n.is_finite().then_some(n)
}

// ---------------------------------------------------------------- JS Date subset
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    super::hub_common::days_from_civil(y, m, d)
}
fn civil_from_days(z: i64) -> (i64, i64, i64) {
    super::hub_common::civil_from_days(z)
}
fn leap(y: i64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}
fn days_in_month(y: i64, m: i64) -> i64 {
    match m {
        2 if leap(y) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}
/// `new Date(ms).toISOString()` (also the ±YYYYYY form outside 0000-9999)
pub fn to_iso(ms: f64) -> String {
    let ms = ms as i64;
    let days = ms.div_euclid(86_400_000);
    let rest = ms.rem_euclid(86_400_000);
    let (y, m, d) = civil_from_days(days);
    let year = if (0..=9999).contains(&y) { format!("{y:04}") } else if y < 0 { format!("-{:06}", -y) } else { format!("+{y:06}") };
    format!("{year}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z", rest / 3_600_000, rest / 60_000 % 60, rest / 1000 % 60, rest % 1000)
}
/// `Date.parse(s)` for strings that passed the `stamp` pattern (V8's ISO rules), None = NaN
fn parse_stamp(s: &str) -> Option<f64> {
    let c = re(r"^([0-9]{4})-([0-9]{2})-([0-9]{2})T([0-9]{2}):([0-9]{2})(?::([0-9]{2})(?:\.([0-9]+))?)?(Z|([+-])([0-9]{2}):([0-9]{2}))$").captures(s)?;
    let n = |i: usize| c.get(i).map(|m| m.as_str().parse::<i64>().unwrap_or(0)).unwrap_or(0);
    let (y, mo, d, h, mi, sec) = (n(1), n(2), n(3), n(4), n(5), n(6));
    let frac = c.get(7).map(|m| m.as_str()).unwrap_or("");
    let ms: i64 = format!("{:0<3}", &frac[..frac.len().min(3)]).parse().unwrap_or(0);
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || mi > 59 || sec > 59 {
        return None;
    }
    if h > 24 || (h == 24 && (mi != 0 || sec != 0 || ms != 0)) {
        return None;
    }
    let mut offset = 0i64;
    if c.get(9).is_some() {
        let (oh, om) = (n(10), n(11));
        if oh > 23 || om > 59 {
            return None;
        }
        offset = (oh * 60 + om) * (if &c[9] == "-" { -1 } else { 1 });
    }
    let t = days_from_civil(y, mo, 1) + d - 1;
    let v = ((t * 24 + h) * 60 + mi - offset) * 60_000 + sec * 1000 + ms;
    ((v as f64).abs() <= 8.64e15).then_some(v as f64)
}
/// `stamp(v)`: the ISO time of an execution, normalised to toISOString()
pub fn stamp(v: Option<&Value>) -> Option<String> {
    let s = text(v);
    if !re(r"^[0-9]{4}-[0-9][0-9]-[0-9][0-9]T[0-9][0-9]:[0-9][0-9](?::[0-9][0-9](?:\.[0-9]+)?)?(?:Z|[+-][0-9][0-9]:[0-9][0-9])$").is_match(&s) {
        return None;
    }
    parse_stamp(&s).map(to_iso)
}
/// `date(v)`: YYYY-MM-DD (also from YYYYMMDD) when it is a real calendar day
pub fn date(v: Option<&Value>) -> Option<String> {
    let mut s = text(v);
    if let Some(c) = re(r"^([0-9]{4})([0-9]{2})([0-9]{2})$").captures(&s) {
        s = format!("{}-{}-{}", &c[1], &c[2], &c[3]);
    }
    let c = re(r"^([0-9]{4})-([0-9]{2})-([0-9]{2})$").captures(&s)?;
    let (y, m, d): (i64, i64, i64) = (c[1].parse().ok()?, c[2].parse().ok()?, c[3].parse().ok()?);
    ((1..=12).contains(&m) && d >= 1 && d <= days_in_month(y, m)).then_some(s)
}
/// `new Intl.DateTimeFormat('en-CA',{timeZone,year:'numeric',month:'2-digit',day:'2-digit'}).format(new Date(ms))`
fn day_in(ms: f64, zone: &str) -> String {
    let ts = jiff::Timestamp::from_millisecond(ms as i64).ok();
    let tz = jiff::tz::TimeZone::get(zone).ok();
    let (y, m, d) = match (ts, tz) {
        (Some(ts), Some(tz)) => {
            let dt = ts.to_zoned(tz).datetime();
            (dt.year() as i64, dt.month() as i64, dt.day() as i64)
        }
        _ => {
            // outside jiff's range (year 10000 from 9999-12-31 with an offset): the zone's standard offset
            let off = if zone == "Asia/Seoul" { 9 * 3_600_000 } else { -5 * 3_600_000 };
            civil_from_days((ms as i64 + off).div_euclid(86_400_000))
        }
    };
    // Intl prints the era year: year 0 is "1" (1 BC), -1 is "2"
    let year = if y >= 1 { y } else { 1 - y };
    format!("{year}-{m:02}-{d:02}")
}

// ---------------------------------------------------------------- normalize / fromToss
const PROVIDERS: [&str; 6] = ["toss", "kis", "kiwoom", "ls", "meritz", "daishin"];

/// `normalize(r)`: Ok(None) = refused; Err = the TypeError of reading a property of null/undefined.
pub fn normalize(r: &Value) -> Result<Option<Value>, String> {
    if r.is_null() || crate::ipc::is_undef(r) {
        return Err(format!("Cannot read properties of {} (reading 'provider')", if r.is_null() { "null" } else { "undefined" }));
    }
    let provider = text(get(r, "provider"));
    let account_id = text(get(r, "accountId"));
    let order_id = text(get(r, "orderId"));
    let execution_id = text(get(r, "executionId"));
    let upper = text(get(r, "symbol")).to_uppercase();
    let symbol = if upper.len() > 1 && upper.starts_with('A') && upper.as_bytes()[1].is_ascii_digit() { upper[1..].to_string() } else { upper };
    let quantity = number(get(r, "quantity"));
    let price = number(get(r, "price"));
    let executed_at = stamp(get(r, "executedAt"));
    let trade_date = date(get(r, "tradeDate"));
    let aggregate_kind = get(r, "kind").and_then(Value::as_str) == Some("aggregate");
    let side = get(r, "side").and_then(Value::as_str).filter(|s| *s == "BUY" || *s == "SELL");
    let currency = get(r, "currency").and_then(Value::as_str).filter(|s| *s == "KRW" || *s == "USD");
    let (Some(side), Some(currency)) = (side, currency) else { return Ok(None) };
    let (Some(q), Some(p)) = (quantity, price) else { return Ok(None) };
    if !PROVIDERS.contains(&provider.as_str())
        || account_id.is_empty()
        || len16(&account_id) > 128
        || order_id.is_empty()
        || len16(&order_id) > 100
        || !re(r"^[-A-Z0-9.]{1,20}$").is_match(&symbol)
        || !(q > 0.0)
        || !(p > 0.0)
        || q > 1e10
        || p > 1e12
        || (executed_at.is_none() && trade_date.is_none())
    {
        return Ok(None);
    }
    // No stable execution id => one cumulative snapshot per order. Never manufacture individual fills.
    let aggregate = aggregate_kind || execution_id.is_empty();
    let day = match &trade_date {
        Some(d) => d.clone(),
        None => day_in(parse_stamp_iso(executed_at.as_deref().unwrap()), if currency == "KRW" { "Asia/Seoul" } else { "America/New_York" }),
    };
    let demo = truthy(get(r, "demo"));
    let id = hash(&json!([
        provider,
        account_id,
        demo,
        order_id,
        if aggregate { "aggregate".to_string() } else { execution_id.clone() },
        if aggregate && provider != "toss" { day.clone() } else { String::new() }
    ]));
    let fee = number(get(r, "fee")).filter(|f| *f >= 0.0).map(num).unwrap_or(Value::Null);
    let tax = number(get(r, "tax")).filter(|f| *f >= 0.0).map(num).unwrap_or(Value::Null);
    let mut o = Map::new();
    o.insert("id".into(), json!(id));
    o.insert("provider".into(), json!(provider));
    o.insert("accountId".into(), json!(account_id));
    o.insert("accountLabel".into(), json!(slice16(&text(get(r, "accountLabel")), 100)));
    o.insert("demo".into(), json!(demo));
    o.insert("orderId".into(), json!(order_id));
    o.insert("executionId".into(), json!(if aggregate { String::new() } else { execution_id }));
    o.insert("symbol".into(), json!(symbol));
    o.insert("name".into(), json!(slice16(&text(get(r, "name")), 80)));
    o.insert("side".into(), json!(side));
    o.insert("quantity".into(), num(q));
    o.insert("price".into(), num(p));
    o.insert("currency".into(), json!(currency));
    o.insert("executedAt".into(), executed_at.clone().map(Value::String).unwrap_or(Value::Null));
    o.insert("tradeDate".into(), json!(day));
    o.insert("precision".into(), json!(if executed_at.is_some() { "time" } else { "day" }));
    o.insert("kind".into(), json!(if aggregate { "aggregate" } else { "execution" }));
    o.insert("fee".into(), fee);
    o.insert("tax".into(), tax);
    Ok(Some(Value::Object(o)))
}
/// Date.parse of a toISOString() result
fn parse_stamp_iso(s: &str) -> f64 {
    if let Some(v) = parse_stamp(s) {
        return v;
    }
    // ±YYYYYY form
    let c = re(r"^([+-])([0-9]{6})-([0-9]{2})-([0-9]{2})T([0-9]{2}):([0-9]{2}):([0-9]{2})\.([0-9]{3})Z$").captures(s);
    let Some(c) = c else { return f64::NAN };
    let n = |i: usize| c[i].parse::<i64>().unwrap_or(0);
    let y = if &c[1] == "-" { -n(2) } else { n(2) };
    let t = days_from_civil(y, n(3), n(4));
    (((t * 24 + n(5)) * 60 + n(6)) * 60_000 + n(7) * 1000 + n(8)) as f64
}

/// `{...a, ...b}`: b's keys overwrite in place, new keys appended
fn spread(a: &Value, b: Vec<(&str, Value)>) -> Value {
    let mut m = a.as_object().cloned().unwrap_or_default();
    for (k, v) in b {
        m.insert(k.into(), v);
    }
    Value::Object(m)
}
fn or_undef(v: Option<&Value>) -> Value {
    super::desk_services::or_undef(v)
}
/// `a ?? b` over possibly-missing members
fn coalesce(a: Option<&Value>, b: Option<&Value>) -> Value {
    if nullish(a) {
        or_undef(b.filter(|v| !crate::ipc::is_undef(v)))
    } else {
        a.unwrap().clone()
    }
}
fn prop<'a>(v: &'a Value, k: &str) -> Result<Option<&'a Value>, String> {
    if v.is_null() || crate::ipc::is_undef(v) {
        return Err(format!("Cannot read properties of {} (reading '{k}')", if v.is_null() { "null" } else { "undefined" }));
    }
    Ok(get(v, k))
}

/// `fromToss(o, account)`: the executions of one Toss order (individual fills when every fill has an id, else one
/// cumulative record). Err = TypeError text.
pub fn from_toss(o: &Value, account: &Value) -> Result<Vec<Value>, String> {
    let sym = prop(o, "symbol")?;
    let side = if truthy(get(o, "side")) { get(o, "side") } else { get(o, "orderSide") };
    let currency = if truthy(get(o, "currency")) {
        o["currency"].clone()
    } else {
        json!(if re(r"^[0-9][0-9A-Z]{5}$").is_match(&super::desk_services::str_of(sym)) { "KRW" } else { "USD" })
    };
    let base = spread(
        account,
        vec![("provider", json!("toss")), ("symbol", or_undef(sym)), ("name", or_undef(get(o, "name"))), ("side", or_undef(side)), ("orderId", or_undef(get(o, "orderId"))), ("currency", currency)],
    );
    let execution = get(o, "execution");
    let entries = match get(o, "executions") {
        Some(Value::Array(a)) => Some(a.clone()),
        _ => match execution.filter(|e| !e.is_null()).and_then(|e| get(e, "items")) {
            Some(Value::Array(a)) => Some(a.clone()),
            _ => None,
        },
    };
    if let Some(entries) = entries {
        let mut valid = vec![];
        for e in &entries {
            let rec = spread(
                &base,
                vec![
                    ("executionId", or_undef(prop(e, "executionId")?)),
                    ("quantity", coalesce(get(e, "filledQuantity"), get(e, "quantity"))),
                    ("price", coalesce(get(e, "filledPrice"), get(e, "price"))),
                    ("executedAt", coalesce(get(e, "filledAt"), get(e, "executedAt"))),
                    ("tradeDate", or_undef(get(e, "tradeDate"))),
                    ("fee", or_undef(get(e, "commission"))),
                    ("tax", or_undef(get(e, "tax"))),
                ],
            );
            if let Some(r) = normalize(&rec)? {
                valid.push(r);
            }
        }
        if !valid.is_empty() && valid.iter().all(|r| r["kind"] == "execution") {
            return Ok(valid);
        }
    }
    let empty = json!({});
    let e = execution.filter(|e| truthy(Some(e))).unwrap_or(&empty);
    let rec = spread(
        &base,
        vec![
            ("kind", json!("aggregate")),
            ("quantity", coalesce(get(e, "filledQuantity"), get(o, "filledQuantity"))),
            ("price", coalesce(get(e, "averageFilledPrice"), get(o, "averageFilledPrice"))),
            ("executedAt", coalesce(get(e, "filledAt"), get(o, "filledAt"))),
            ("tradeDate", coalesce(get(e, "tradeDate"), get(o, "tradeDate"))),
            ("fee", or_undef(get(e, "commission"))),
            ("tax", or_undef(get(e, "tax"))),
        ],
    );
    Ok(normalize(&rec)?.into_iter().collect())
}

// ---------------------------------------------------------------- TradeJournal
pub struct TradeJournal {
    pub file: PathBuf,
    pub secure: Arc<dyn Secure>,
    pub locked: Arc<dyn Fn() -> bool + Send + Sync>,
    pub clock: Arc<dyn Fn() -> f64 + Send + Sync>,
    pub uuid: Arc<dyn Fn() -> String + Send + Sync>,
    /// Held from the read to the write of `merge` / `note` (both have no await): the merge of a sync runs after its network
    /// wait, on another thread than a `journal:note` of the same moment. The JS main thread did these one after another.
    pub turn: Mutex<()>,
}

fn str_eq(a: Option<&Value>, b: Option<&Value>) -> bool {
    super::hub_common::js_eq(a, b)
}

impl TradeJournal {
    fn seal(&self, s: &str) -> Result<String, String> {
        use base64::Engine as _;
        if !self.secure.available() {
            return Err(l("en103.main.journal.noSecure"));
        }
        self.secure.encrypt(s).map(|b| base64::engine::general_purpose::STANDARD.encode(b))
    }
    fn unseal(&self, s: &str) -> Result<String, String> {
        self.secure.decrypt(&super::toss_api::lenient_b64(s))
    }
    fn locked_check(&self) -> Result<(), String> {
        if (self.locked)() {
            return Err(l("en103.main.journal.locked"));
        }
        Ok(())
    }
    /// `read()`: the decrypted `{version:1, records}` object (as parsed, extra members kept)
    pub fn read(&self) -> Result<Value, String> {
        self.locked_check()?;
        if !self.file.exists() {
            return Ok(json!({"version": 1, "records": []}));
        }
        self.read_inner().map_err(|_| l("en103.main.journal.readFail"))
    }
    fn read_inner(&self) -> Result<Value, String> {
        let bytes = std::fs::read(&self.file).map_err(|e| e.to_string())?;
        let envelope: Value = penny_core::user_json::parse(&String::from_utf8_lossy(&bytes)).map_err(|e| e.to_string())?;
        let one = |v: Option<&Value>| v.and_then(Value::as_f64) == Some(1.0);
        if envelope.is_null() || !one(get(&envelope, "version")) {
            return Err("version".into());
        }
        let Some(enc) = get(&envelope, "encrypted").and_then(Value::as_str) else { return Err("encrypted".into()) };
        let plain = self.unseal(enc)?;
        let data: Value = penny_core::user_json::parse(&plain).map_err(|e| e.to_string())?;
        if data.is_null() || !one(get(&data, "version")) {
            return Err("version".into());
        }
        let Some(records) = get(&data, "records").and_then(Value::as_array) else { return Err("records".into()) };
        for r in records {
            match normalize(r)? {
                Some(n) if str_eq(n.get("id"), get(r, "id")) => {}
                _ => return Err("record".into()),
            }
        }
        Ok(super::toss_api::js_norm(data))
    }
    /// `write(data)`: sealed, written through a temp file, the previous file kept as `.bak`
    pub fn write(&self, data: &Value) -> Result<(), String> {
        self.locked_check()?;
        let encrypted = self.seal(&stringify(data))?;
        let temp = PathBuf::from(format!("{}.{}.tmp", self.file.to_string_lossy(), (self.uuid)()));
        if let Some(d) = self.file.parent() {
            std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
        }
        let r = (|| -> Result<(), String> {
            use std::io::Write as _;
            let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(&temp).map_err(|e| e.to_string())?;
            f.write_all(stringify(&json!({"version": 1, "encrypted": encrypted})).as_bytes()).map_err(|e| e.to_string())?;
            drop(f);
            if self.file.exists() {
                std::fs::copy(&self.file, format!("{}.bak", self.file.to_string_lossy())).map_err(|e| e.to_string())?;
            }
            std::fs::rename(&temp, &self.file).map_err(|e| e.to_string())
        })();
        if temp.exists() {
            let _ = std::fs::remove_file(&temp);
        }
        r
    }
    fn now_iso(&self) -> String {
        to_iso((self.clock)())
    }
    /// `merge(input)` -> {added, updated, total}
    pub fn merge(&self, input: &Value) -> Result<Value, String> {
        let _turn = self.turn.lock().unwrap_or_else(|e| e.into_inner());
        let data = self.read()?;
        let mut map: Map<String, Value> = Map::new();
        for r in get(&data, "records").and_then(Value::as_array).cloned().unwrap_or_default() {
            map.insert(js_string(r.get("id").unwrap_or(&Value::Null)), r);
        }
        let (mut added, mut updated) = (0u64, 0u64);
        let items: Vec<Value> = match input {
            Value::Array(a) => a.clone(),
            Value::String(_) => vec![],
            _ => return Err("input is not iterable".into()),
        };
        for raw in &items {
            let Some(r) = normalize(raw)? else { continue };
            let id = r["id"].as_str().unwrap().to_string();
            let old = map.get(&id).cloned();
            if let Some(o) = &old {
                if r["kind"] == "aggregate" && r["quantity"].as_f64().unwrap_or(f64::NAN) < get(o, "quantity").map(super::sec_common::js_number).unwrap_or(f64::NAN) {
                    continue;
                }
            }
            let og = |k: &str| old.as_ref().and_then(|o| get(o, k)).cloned();
            let mut next = r.as_object().cloned().unwrap();
            next.insert("superseded".into(), or_undef(og("superseded").as_ref()));
            next.insert("fee".into(), if r["fee"].is_null() { og("fee").filter(|v| !v.is_null()).unwrap_or(Value::Null) } else { r["fee"].clone() });
            next.insert("tax".into(), if r["tax"].is_null() { og("tax").filter(|v| !v.is_null()).unwrap_or(Value::Null) } else { r["tax"].clone() });
            next.insert("note".into(), og("note").filter(|v| truthy(Some(v))).unwrap_or(json!("")));
            next.insert("firstSeenAt".into(), og("firstSeenAt").filter(|v| truthy(Some(v))).unwrap_or_else(|| json!(self.now_iso())));
            match old {
                None => {
                    added += 1;
                    map.insert(id, Value::Object(next));
                }
                Some(o) => {
                    let mut cmp = o.as_object().cloned().unwrap_or_default();
                    cmp.insert("updatedAt".into(), crate::ipc::undef());
                    let next_v = Value::Object(next.clone());
                    if stringify(&Value::Object(cmp)) != stringify(&next_v) {
                        updated += 1;
                        next.insert("updatedAt".into(), json!(self.now_iso()));
                        map.insert(id, Value::Object(next));
                    }
                }
            }
        }
        // A provider may change from order summaries to individual fills. Keep both source
        // records, but count just one representation until the individual set is complete.
        let mut groups: Map<String, Value> = Map::new();
        for (id, r) in map.iter() {
            let key = stringify(&json!([
                or_undef(get(r, "provider")),
                or_undef(get(r, "accountId")),
                or_undef(get(r, "demo")),
                or_undef(get(r, "orderId")),
                if get(r, "provider").and_then(Value::as_str) == Some("toss") { json!("") } else { or_undef(get(r, "tradeDate")) }
            ]));
            match groups.get_mut(&key) {
                Some(Value::Array(a)) => a.push(json!(id)),
                _ => {
                    groups.insert(key, json!([id]));
                }
            }
        }
        for ids in groups.values() {
            let ids: Vec<String> = ids.as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_string()).collect();
            let kind = |id: &String| map.get(id).and_then(|r| get(r, "kind")).and_then(Value::as_str).map(str::to_string);
            let Some(aggregate) = ids.iter().find(|id| kind(id).as_deref() == Some("aggregate")).cloned() else { continue };
            let fills: Vec<&String> = ids.iter().filter(|id| kind(id).as_deref() == Some("execution")).collect();
            if fills.is_empty() {
                continue;
            }
            let q = |id: &String| map.get(id).and_then(|r| get(r, "quantity")).map(super::sec_common::js_number).unwrap_or(f64::NAN);
            let sum = fills.iter().fold(0.0, |n, id| n + q(id));
            let covered = sum >= q(&aggregate) - 1e-9;
            for id in &ids {
                let hidden = if *id == aggregate { covered } else { !covered };
                let r = map.get_mut(id).unwrap();
                if !str_eq(get(r, "superseded"), Some(&json!(hidden))) {
                    r.as_object_mut().unwrap().insert("superseded".into(), json!(hidden));
                    updated += 1;
                }
            }
        }
        if map.len() > 100000 {
            return Err(l("en103.main.journal.tooMany"));
        }
        if added > 0 || updated > 0 {
            self.write(&json!({"version": 1, "records": map.values().cloned().collect::<Vec<_>>()}))?;
        }
        Ok(json!({"added": added, "updated": updated, "total": map.len()}))
    }
    /// `list()`: newest first
    pub fn list(&self) -> Result<Value, String> {
        let data = self.read()?;
        let mut records = get(&data, "records").and_then(Value::as_array).cloned().unwrap_or_default();
        let key = |r: &Value| -> Result<String, String> {
            let k = get(r, "executedAt").filter(|v| truthy(Some(v))).or(get(r, "tradeDate"));
            match k {
                Some(Value::String(s)) => Ok(s.clone()),
                _ => Err("localeCompare is not a function".into()),
            }
        };
        // the comparator only runs (and only throws) when there are two or more records
        if records.len() < 2 {
            return Ok(Value::Array(records));
        }
        for r in &records {
            key(r)?;
        }
        records.sort_by(|a, b| {
            let (ka, kb) = (key(a).unwrap(), key(b).unwrap());
            kb.encode_utf16().cmp(ka.encode_utf16())
        });
        Ok(Value::Array(records))
    }
    /// `note(id, note)` -> the record
    pub fn note(&self, id: Option<&Value>, note: Option<&Value>) -> Result<Value, String> {
        let note = match note {
            Some(Value::String(s)) if len16(s) <= 6000 => s.clone(),
            _ => return Err(l("en103.main.journal.memo")),
        };
        let _turn = self.turn.lock().unwrap_or_else(|e| e.into_inner());
        let mut data = self.read()?;
        let now = self.now_iso();
        let rec = {
            let Some(records) = data.get_mut("records").and_then(Value::as_array_mut) else { return Err(l("en103.main.journal.notFound")) };
            let Some(r) = records.iter_mut().find(|r| str_eq(get(r, "id"), id)) else { return Err(l("en103.main.journal.notFound")) };
            let o = r.as_object_mut().unwrap();
            o.insert("note".into(), json!(note));
            o.insert("updatedAt".into(), json!(now));
            r.clone()
        };
        self.write(&data)?;
        Ok(rec)
    }
}
