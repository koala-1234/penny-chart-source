//! Port of `meritz-engine.cjs` (메리츠증권 Open API: REST candles / holdings over HTTPS, realtime trades over a websocket).
//! The JS class `MeritzEngine extends BrokerEngine` becomes `impl BrokerEngine` blocks used when `provider == "meritz"`
//! (broker_engine.rs dispatches `json`, `accessToken`, `request`, `loadCandles`, `connect` here).
//!
//! Note: the JS meritz engine does not load any DLL (no koffi): it is plain REST + websocket, so nothing is loaded with
//! libloading here either. `macAddress()` (sent as the `mac_address` header, as the Meritz API asks) reads the adapter
//! list like Node's `os.networkInterfaces()` (libuv: adapters that are up with a unicast address, in system order;
//! loopback = internal).
//!
//! Differences: none known besides those of broker_engine.rs.
use super::broker_common::{self as bc, g, n, nn, num, or, s, truthy};
use super::broker_engine::{kst_stamp, BrokerEngine, Reply, R};
use super::main_locale::l;
use serde_json::{json, Map, Value};
use tokio_tungstenite::tungstenite::Message;

const ALLOWED: [&str; 5] = ["/market/v1/investors", "/market/v1/candles/days", "/market/v1/candles/minutes", "/accounts/v1/me/holdings", "/accounts/v1/me/deposit"];

/// `macAddress()`: first non-internal adapter's MAC, upper-case hex without ':'
pub fn mac_address() -> R<String> {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::NetworkManagement::IpHelper::*;
        use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
        use windows::Win32::Networking::WinSock::AF_UNSPEC;
        let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
        let mut size: u32 = 15000;
        let mut buf: Vec<u64> = Vec::new();
        let mut ok = false;
        for _ in 0..4 {
            buf = vec![0u64; size as usize / 8 + 1];
            let r = GetAdaptersAddresses(AF_UNSPEC.0 as u32, flags, None, Some(buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH), &mut size);
            if r == 0 {
                ok = true;
                break;
            }
            if r != 111 {
                break;
            }
        }
        if ok {
            let mut a = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
            while !a.is_null() {
                let ad = &*a;
                if ad.OperStatus == IfOperStatusUp && !ad.FirstUnicastAddress.is_null() && ad.IfType != 24 {
                    let mac = &ad.PhysicalAddress[..6];
                    if mac.iter().any(|b| *b != 0) {
                        return Ok(mac.iter().map(|b| format!("{b:02X}")).collect());
                    }
                }
                a = ad.Next;
            }
        }
    }
    Err(l("ui.11d135cbc2e6"))
}

fn read<'a>(r: &'a Value, k: &str) -> R<Option<&'a Value>> {
    match r {
        Value::Null => Err(format!("Cannot read properties of null (reading '{k}')")),
        Value::Object(m) => Ok(m.get(k)),
        _ => Ok(None),
    }
}
fn six_digits(t: &str) -> bool {
    t.len() == 6 && t.bytes().all(|b| b.is_ascii_digit())
}

/// `normalizeMeritz(data, interval, now)`
pub fn normalize_meritz(data: &Value, interval: &str, now: f64) -> R<Vec<Value>> {
    let minute = interval == "1m";
    let list = match read(data, "data")? {
        Some(Value::Array(a)) => a.clone(),
        _ => vec![],
    };
    let mut rows = vec![];
    for r in list {
        let keep = if minute {
            let h = read(&r, "cntg_hour")?;
            six_digits(&s(Some(or(h, Some(&json!(""))).unwrap())))
        } else {
            super::broker_flow::date_of(read(&r, "date")?).is_some()
        };
        if !keep {
            continue;
        }
        let date = if minute { json!(bc::kst_parts(now)?.0) } else { r.get("date").cloned().unwrap_or(Value::Null) };
        let date_v = if minute || r.get("date").is_some() { Some(&date) } else { None };
        let zero = json!("000000");
        let stamp = kst_stamp(date_v, if minute { r.get("cntg_hour") } else { Some(&zero) })?;
        rows.push(json!({
            "timestamp": bc::iso(bc::parse_date(&stamp) + if minute { 60000.0 } else { 0.0 })?,
            "openPrice": s(r.get("oprc")), "highPrice": s(r.get("hprc")), "lowPrice": s(r.get("lprc")),
            "closePrice": s(nn(r.get("stck_prpr"), r.get("stck_clpr"))), "volume": s(nn(r.get("cntg_vol"), r.get("acml_vol"))), "currency": "KRW"
        }));
    }
    let f = |c: &Value, k: &str| n(c.get(k));
    rows.retain(|r| {
        ["openPrice", "highPrice", "lowPrice", "closePrice", "volume"].iter().all(|k| f(r, k).is_finite())
            && f(r, "closePrice") > 0.0
            && f(r, "volume") >= 0.0
            && f(r, "highPrice") >= f(r, "openPrice").max(f(r, "closePrice"))
            && f(r, "lowPrice") <= f(r, "openPrice").min(f(r, "closePrice"))
    });
    rows.sort_by(|a, b| bc::parse_v(a.get("timestamp")).partial_cmp(&bc::parse_v(b.get("timestamp"))).unwrap_or(std::cmp::Ordering::Equal));
    Ok(rows)
}

impl BrokerEngine {
    pub(crate) async fn meritz_json(&self, url: &str, method: &str, headers: Vec<(String, String)>, body: Option<Vec<u8>>) -> R<Reply> {
        let res = bc::fetch(method, url, headers, body, 15000).await?;
        let data = res.json().map_err(|_| l("ui.955ca75eb946"))?;
        let cd = read(&data, "rsp_cd")?;
        let allowed: &[&str] = if url.contains("/accounts/") { &["5766"] } else { &["0000"] };
        if !res.ok() || (truthy(cd) && !allowed.contains(&s(cd).as_str())) {
            let m = or(data.get("rsp_msg"), None).map(|v| s(Some(v))).unwrap_or_else(|| l("ui.6f628fb0e9f2"));
            return Err(format!("{}{}", l("ui.7e91785d2d6b"), self.redact(&m)));
        }
        Ok(Reply { data, headers: bc::Resp { body: vec![], ..res } })
    }
    pub(crate) async fn meritz_fetch_token(&self) -> R<String> {
        let body = bc::search_params(&[("grant_type".into(), "client_credentials".into()), ("client_id".into(), self.ps("appKey")), ("client_secret".into(), self.ps("appSecret")), ("scope".into(), "login".into())]);
        let r = self.json(&format!("{}/oauth2/token", self.base()), "POST", vec![("Content-Type".into(), "application/x-www-form-urlencoded".into())], Some(body.into_bytes())).await?;
        let v = r.data.get("access_token").filter(|v| truthy(Some(v))).cloned();
        let Some(v) = v else { return Err(l("ui.a0716529cc26")) };
        let exp = self.now() + n(or(r.data.get("expires_in"), Some(&json!(43200)))) * 1000.0;
        self.set_token(v, exp).await
    }
    /// `request(endpoint, {query})`: only the allowlisted read-only GETs (an order endpoint can never be reached here)
    pub(crate) async fn meritz_request(&self, endpoint: &str, opts: &Value) -> R<Reply> {
        if !ALLOWED.contains(&endpoint) {
            return Err(l("ui.17a6d4f474cd"));
        }
        let mut q = self.queue.lock().await;
        let token = self.access_token().await?;
        let wait = *q - self.now();
        if wait > 0.0 {
            tokio::time::sleep(std::time::Duration::from_millis(wait.ceil() as u64)).await;
        }
        *q = self.now() + 150.0;
        let url = bc::with_query(&format!("{}{endpoint}", self.base()), Some(opts.get("query").unwrap_or(&json!({}))));
        let headers = vec![("Authorization".into(), format!("Bearer {token}")), ("Content-Type".into(), "application/json; charset=utf-8".into()), ("mac_address".into(), mac_address()?)];
        let r = self.json(&url, "GET", headers, None).await;
        drop(q);
        r
    }
    pub(crate) async fn meritz_load_candles(&self, req: &Value) -> R<Value> {
        let symbol = super::broker_flow::symbol_of(req.get("symbol"))?;
        let interval = req.get("interval").and_then(Value::as_str).filter(|i| *i == "1m" || *i == "1d").map(String::from);
        let Some(interval) = interval else { return Err(l("ui.9bf73f1edef6")) };
        let minute = interval == "1m";
        let bv = req.get("before").filter(|v| truthy(Some(v)));
        if bv.is_some() && !bc::parse_v(bv).is_finite() {
            return Err(l("ui.b94c1327faaf"));
        }
        if minute && bv.is_some() {
            return Ok(json!({"provider": "meritz", "candles": [], "nextBefore": null}));
        }
        let now = self.now();
        let (at_date, at_time) = bc::kst_parts(now)?;
        let weekday = (((now + 9.0 * 3_600_000.0) / 86_400_000.0).floor() as i64 + 4).rem_euclid(7);
        if minute && (weekday == 0 || weekday == 6 || at_time.as_str() < "090000" || at_time.as_str() > "153000") {
            return Err(l("ui.d81a69311ff5"));
        }
        let before = if bv.is_some() { bc::parse_v(bv) } else { now };
        let to = bc::kst_parts(before)?.0;
        let from = bc::kst_parts(before - 366.0 * 86_400_000.0)?.0;
        if minute {
            let session = self.request("/market/v1/candles/days", &json!({"query": {"mrkt_div_code": "J", "iscd": symbol, "mod_stpr_cls_code": "0", "from": at_date, "to": at_date}})).await?;
            let ok = matches!(read(&session.data, "data")?, Some(Value::Array(a)) if a.iter().any(|r| r.get("date") == Some(&json!(at_date))));
            if !ok {
                return Err(l("ui.f73a6ba25e4b"));
            }
        }
        let mut q = Map::new();
        q.insert("mrkt_div_code".into(), json!("J"));
        q.insert("iscd".into(), json!(symbol));
        if minute {
            q.insert("hour_cls_code".into(), json!("60"));
        } else {
            q.insert("mod_stpr_cls_code".into(), json!(if req.get("adjusted") == Some(&Value::Bool(false)) { "0" } else { "1" }));
            q.insert("from".into(), json!(from));
            q.insert("to".into(), json!(to));
        }
        let r = self.request(&format!("/market/v1/candles/{}", if minute { "minutes" } else { "days" }), &json!({"query": q})).await?;
        let rows = normalize_meritz(&r.data, &interval, self.now())?;
        if minute && rows.is_empty() {
            return Err(l("ui.bda30caac526"));
        }
        let limit = if bv.is_some() { before } else { f64::INFINITY };
        let candles: Vec<Value> = rows.into_iter().filter(|c| bc::parse_v(c.get("timestamp")) <= limit).collect();
        let next = if !minute && !candles.is_empty() { json!(bc::iso(bc::parse_v(candles[0].get("timestamp")) - 1.0)?) } else { Value::Null };
        Ok(json!({"provider": "meritz", "candles": candles, "nextBefore": next}))
    }
    pub(crate) async fn meritz_connect(&self, g0: u64) {
        match self.access_token().await {
            Ok(token) => {
                if g0 != self.gen() {
                    return;
                }
                let me = self.me();
                self.st.lock().unwrap().socket = true;
                let h = tokio::spawn(async move { me.socket(g0, "wss://openapi.imeritz.com:29443/websocket".into(), token, String::new()).await });
                self.add_task(h);
            }
            Err(e) => {
                if g0 != self.gen() {
                    return;
                }
                self.state_event("error", &e);
                self.spawn_connect(Some(15000));
            }
        }
    }
    /// `ws.on('message')` of the Meritz socket
    pub(crate) fn meritz_message(&self, g0: u64, text: &str) -> Vec<Message> {
        if g0 != self.gen() {
            return vec![];
        }
        let r: R<()> = (|| {
            let d: Value = serde_json::from_str(text).map_err(|_| super::market_common::json_parse_error(text))?;
            let rc = read(&d, "rsp_cd")?;
            let ok = |v: Option<&Value>| matches!(v, Some(Value::String(x)) if x == "0000" || x == "0001");
            let hrc = g(d.get("header"), "rsp_cd");
            if (truthy(rc) && !ok(rc)) || (truthy(hrc) && !ok(hrc)) {
                let m = or(or(d.get("rsp_msg"), g(d.get("header"), "rsp_msg")), None).cloned().unwrap_or(json!(l("ui.1bb7c507c861")));
                return Err(s(Some(&m)));
            }
            let r = d.get("body");
            if g(d.get("header"), "tr_cd") != Some(&json!("ohhts_stck_cntg")) || g(r, "hour_cls_code") != Some(&json!("0")) {
                return Ok(());
            }
            let r = r.unwrap();
            let src = if truthy(r.get("shrn_iscd")) { r.get("shrn_iscd") } else { g(d.get("header"), "tr_key") };
            let symbol = super::broker_flow::symbol_of(src)?;
            let price = n(r.get("prpr"));
            let volume = n(r.get("cntg_vol"));
            if !self.symbols().contains(&json!(symbol)) || !price.is_finite() || price <= 0.0 || !volume.is_finite() || volume < 0.0 {
                return Ok(());
            }
            self.st.lock().unwrap().received_ticks += 1;
            let ts = kst_stamp(Some(&json!(bc::kst_parts(self.now())?.0)), r.get("bsop_hour"))?;
            self.emit(json!({"type": "message", "provider": "meritz", "topic": format!("trade:KR:{symbol}"), "data": {"symbol": symbol, "price": num(price), "volume": num(volume), "timestamp": ts}}));
            Ok(())
        })();
        if let Err(e) = r {
            self.state_event("error", &e);
        }
        vec![]
    }
}
