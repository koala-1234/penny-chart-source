//! Port of root `compass-history.cjs`: the Market Compass local daily reader (`createCompassHistory(app)`), i.e. the
//! market data engine's `get_daily` behind a per-symbol result cache (memory + `<userData>/compass-local-cache-v1/<SYM>.json.gz`)
//! keyed on a fingerprint of the files that decide the result (`history_fingerprint`). No channels of its own: the JS
//! `compass:history` / `compass:history-batch` channels are registered by window-manager.cjs (`readCompassHistory(req)`), and data-diagnostics /
//! toss-backend call the reader directly. Use `compass_history::reader().read(&req).await`.
//! Differences: the cache file's gzip bytes come from flate2, not zlib (same JSON inside); temp names use random hex.
//! The fingerprint (sha256 over the same JSON text, `stat.mtimeMs` computed as Node does) equals the JS one for the same
//! files (contract test computes both on one folder).
use super::history_store::{date_parse, now_ms};
use super::market_data::{engine, js_num_str, mtime_ms, Engine};
use super::ui_common::{js_stringify, num};
use crate::jsutil::js_string;
use flate2::{read::GzDecoder, write::GzEncoder, Compression};
use futures_util::future::{BoxFuture, FutureExt, Shared};
use penny_core::history_store::util::iso;
use serde_json::{json, Value};
use sha2::Digest;
use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

/// Insertion-ordered map with first-in eviction (the JS `Map` caches of this module).
struct OrdMap<V> {
    map: HashMap<String, V>,
    order: VecDeque<String>,
}
impl<V: Clone> OrdMap<V> {
    fn new() -> Self {
        OrdMap { map: HashMap::new(), order: VecDeque::new() }
    }
    fn get(&self, k: &str) -> Option<V> {
        self.map.get(k).cloned()
    }
    fn set(&mut self, k: &str, v: V) {
        if self.map.insert(k.to_string(), v).is_none() {
            self.order.push_back(k.to_string());
        }
    }
    fn len(&self) -> usize {
        self.map.len()
    }
    fn drop_first(&mut self) {
        if let Some(k) = self.order.pop_front() {
            self.map.remove(&k);
        }
    }
}

/// US tickers, Korean 6-digit codes (005930, 0001P0) and the two Korean indices.
pub fn valid_symbol(s: &str) -> bool {
    let b = s.as_bytes();
    let us = !b.is_empty() && b.len() <= 20 && b[0].is_ascii_uppercase() && b[1..].iter().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == b'.' || *c == b'-');
    let kr = b.len() == 6 && b[0].is_ascii_digit() && b[1..].iter().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit());
    us || kr
}

fn gunzip_max(bytes: &[u8], max: usize) -> Option<Vec<u8>> {
    let mut out = vec![];
    GzDecoder::new(bytes).take(max as u64 + 1).read_to_end(&mut out).ok()?;
    (out.len() <= max).then_some(out)
}
fn sha1_hex(s: &str) -> String {
    let mut h = sha1::Sha1::new();
    h.update(s.as_bytes());
    hex(&h.finalize())
}
fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}
fn today_cut_ms() -> f64 {
    let d = &iso(now_ms())[..10];
    penny_core::history_store::util::parse_date(&format!("{d}T00:00:00Z"))
}
fn st_stamp(md: &std::fs::Metadata) -> Value {
    json!([md.len(), num(mtime_ms(md))])
}
fn lt(v: &Value, cut: f64) -> bool {
    v.as_f64().is_some_and(|x| x < cut)
}

struct Stamp {
    size: u64,
    mtime: f64,
    cut: f64,
    /// `JSON.stringify(stamp)`: kept as text so a repeat fingerprint neither clones nor re-serialises it
    stamp: Arc<str>,
}
fn rollup_stamps() -> &'static Mutex<OrdMap<Arc<Stamp>>> {
    static M: OnceLock<Mutex<OrdMap<Arc<Stamp>>>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(OrdMap::new()))
}
fn daily_stamps() -> &'static Mutex<OrdMap<Arc<Stamp>>> {
    static M: OnceLock<Mutex<OrdMap<Arc<Stamp>>>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(OrdMap::new()))
}
fn chunk_hashes() -> &'static Mutex<OrdMap<String>> {
    static M: OnceLock<Mutex<OrdMap<String>>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(OrdMap::new()))
}

/// The rollup index counts by what it says about days before today: finished months by their description, the month
/// that reaches today by a hash of its bars before today.
fn rollup_stamp(file: &Path, md: &std::fs::Metadata) -> Arc<str> {
    let key = file.to_string_lossy().to_string();
    let cut = today_cut_ms() / 1000.0;
    if let Some(k) = rollup_stamps().lock().unwrap().get(&key) {
        if k.size == md.len() && k.mtime == mtime_ms(md) && k.cut == cut {
            return k.stamp.clone();
        }
    }
    let dir = file.parent().unwrap_or(Path::new("."));
    let before = |i: &Value| -> Value {
        let r = (|| {
            let b = std::fs::read(dir.join(i["file"].as_str()?)).ok()?;
            let data: serde_json::Map<String, Value> = serde_json::from_slice(&gunzip_max(&b, 16 * 1024 * 1024)?).ok()?;
            let mut keys: Vec<&String> = data.keys().collect();
            keys.sort();
            let rows: Vec<Value> = keys
                .iter()
                .map(|k| {
                    let list: Vec<Value> = data[*k].as_array().cloned().unwrap_or_default().into_iter().filter(|r| lt(&r[0], cut)).collect();
                    json!([k, list])
                })
                .collect();
            Some(json!(sha1_hex(&js_stringify(&Value::Array(rows)))))
        })();
        r.unwrap_or_else(|| json!([i.get("count"), i.get("last")]))
    };
    let stamp = (|| {
        let idx: Value = serde_json::from_str(&std::fs::read_to_string(file).ok()?).ok()?;
        let mut out = vec![];
        let empty = serde_json::Map::new();
        let months = idx.get("months").and_then(|m| m.as_object()).unwrap_or(&empty);
        let mut keys: Vec<&String> = months.keys().collect();
        keys.sort();
        for m in keys {
            let i = &months[m];
            if lt(&i["last"], cut) {
                let iv = i.get("intervals").filter(|v| super::market_common::truthy(v)).map(js_string).unwrap_or_default();
                out.push(json!([m, i.get("count"), i.get("first"), i.get("last"), i.get("bytes"), iv]));
            } else {
                out.push(json!([m, "live", i.get("first"), before(i)]));
            }
        }
        out.push(json!([idx.get("summaryMinutes")]));
        Some(Value::Array(out))
    })()
    .unwrap_or_else(|| st_stamp(md));
    let stamp: Arc<str> = js_stringify(&stamp).into();
    let mut m = rollup_stamps().lock().unwrap();
    m.set(&key, Arc::new(Stamp { size: md.len(), mtime: mtime_ms(md), cut, stamp: stamp.clone() }));
    if m.len() > 3000 {
        m.drop_first();
    }
    stamp
}

/// Daily index: months older than about two months by their description, newer months by a hash of their bars before today.
fn daily_stamp(file: &Path, md: &std::fs::Metadata) -> Arc<str> {
    let key = file.to_string_lossy().to_string();
    let cut = today_cut_ms();
    if let Some(k) = daily_stamps().lock().unwrap().get(&key) {
        if k.size == md.len() && k.mtime == mtime_ms(md) && k.cut == cut {
            return k.stamp.clone();
        }
    }
    let dir = file.parent().unwrap_or(Path::new("."));
    let stamp = (|| {
        let idx: Value = serde_json::from_str(&std::fs::read_to_string(file).ok()?).ok()?;
        let recent = now_ms() - 62.0 * 86_400_000.0;
        let mut months = vec![];
        let empty = serde_json::Map::new();
        let ms = idx.get("months").and_then(|m| m.as_object()).unwrap_or(&empty);
        let mut keys: Vec<&String> = ms.keys().collect();
        keys.sort();
        for m in keys {
            let i = &ms[m];
            if lt(&i["last"], recent) {
                months.push(json!([m, i.get("count"), i.get("first"), i.get("last"), i.get("bytes")]));
                continue;
            }
            let chunk = dir.join(js_string(&i["file"]));
            let ck = format!("{}|{}", chunk.to_string_lossy(), js_num_str(cut));
            let h = match chunk_hashes().lock().unwrap().get(&ck) {
                Some(h) => Some(h),
                None => None,
            };
            let h = match h {
                Some(h) => h,
                None => {
                    // a failure here throws in the JS and the whole stamp falls back to size/mtime
                    let b = std::fs::read(&chunk).ok()?;
                    let rows: Vec<Value> = serde_json::from_slice(&gunzip_max(&b, 16 * 1024 * 1024)?).ok()?;
                    let rows: Vec<Value> = rows.into_iter().filter(|r| !(date_parse(r.get("timestamp")) >= cut)).collect();
                    let h = sha1_hex(&js_stringify(&Value::Array(rows)));
                    let mut c = chunk_hashes().lock().unwrap();
                    c.set(&ck, h.clone());
                    if c.len() > 6000 {
                        c.drop_first();
                    }
                    h
                }
            };
            months.push(json!([m, h]));
        }
        let rev = match idx.get("revision") {
            None | Some(Value::Null) => json!(0),
            Some(v) => v.clone(),
        };
        Some(json!([idx.get("version"), rev, months]))
    })()
    .unwrap_or_else(|| st_stamp(md));
    let stamp: Arc<str> = js_stringify(&stamp).into();
    let mut m = daily_stamps().lock().unwrap();
    m.set(&key, Arc::new(Stamp { size: md.len(), mtime: mtime_ms(md), cut, stamp: stamp.clone() }));
    if m.len() > 3000 {
        m.drop_first();
    }
    stamp
}

/// `historyFingerprint(app, engine, symbol, limit, referenceDates)`: sha256 hex.
pub async fn history_fingerprint(user_data: &Path, engine: &Engine, symbol: &str, limit: f64, reference: &[Value]) -> String {
    let config = user_data.join("history-location.json");
    let sources = engine.source_dirs().await;
    let symbol = symbol.to_string();
    let today = iso(now_ms())[..10].to_string();
    let reference = reference.to_vec();
    let cs = config.to_string_lossy().to_string();
    // each job gives the JSON text of its `stamps` entry; the stamp of an index comes as cached text (same characters
    // as serialising the whole array at once)
    let mut jobs = vec![tokio::task::spawn_blocking(move || match std::fs::metadata(&config) {
        Ok(md) => js_stringify(&json!([cs, md.len(), num(mtime_ms(&md))])),
        Err(_) => js_stringify(&json!([cs, null])),
    })];
    let sep = std::path::MAIN_SEPARATOR;
    for dir in &sources {
        for file in [dir.join(format!("{symbol}--1d--adjusted")).join("index.json"), dir.join(format!("{symbol}--1d--adjusted.json.gz")), dir.join(format!("{symbol}--rollup--adjusted")).join("index.json")] {
            jobs.push(tokio::task::spawn_blocking(move || {
                let f = file.to_string_lossy().to_string();
                let with = |stamp: Arc<str>| format!("[{},{stamp}]", js_stringify(&json!(f)));
                match std::fs::metadata(&file) {
                    Ok(md) if f.ends_with(&format!("--rollup--adjusted{sep}index.json")) => with(rollup_stamp(&file, &md)),
                    Ok(md) if f.ends_with(&format!("--1d--adjusted{sep}index.json")) => with(daily_stamp(&file, &md)),
                    Ok(md) => js_stringify(&json!([f, md.len(), num(mtime_ms(&md))])),
                    Err(_) => js_stringify(&json!([f, null])),
                }
            }));
        }
    }
    let mut stamps = vec![];
    for r in futures_util::future::join_all(jobs).await {
        match r {
            Ok(s) => stamps.push(s),
            Err(_) => return String::new(),
        }
    }
    // = js_stringify(&json!([9, num(limit), reference, today, stamps]))
    let text = format!("[9,{},{},{},[{}]]", js_stringify(&num(limit)), js_stringify(&Value::Array(reference)), js_stringify(&json!(today)), stamps.join(","));
    hex(&sha2::Sha256::digest(text.as_bytes()))
}

type SharedRes = Shared<BoxFuture<'static, Result<Value, String>>>;

/// The cached reader (`createCompassHistory(app)` -> `req => Promise`).
pub struct CompassHistory {
    engine: Arc<Engine>,
    user_data: PathBuf,
    dir: PathBuf,
    /// Results as JSON text: up to 700 symbols of daily bars as `Value` trees held hundreds of MB (about 10x the text);
    /// the text parses back to the same value (preserve_order + float_roundtrip).
    memory: Mutex<OrdMap<Arc<str>>>,
    pending: Mutex<HashMap<String, SharedRes>>,
}

static READER: OnceLock<Arc<CompassHistory>> = OnceLock::new();
/// The app's reader over `market_data::engine()`.
pub fn reader() -> Arc<CompassHistory> {
    READER.get_or_init(|| CompassHistory::new(engine())).clone()
}

impl CompassHistory {
    pub fn new(engine: Arc<Engine>) -> Arc<CompassHistory> {
        let user_data = engine.stores.user_data().to_path_buf();
        Arc::new(CompassHistory { dir: user_data.join("compass-local-cache-v1"), user_data, engine, memory: Mutex::new(OrdMap::new()), pending: Mutex::new(HashMap::new()) })
    }
    /// `readCompassHistory({symbol, limit, referenceDates})` -> `getDaily` result (`local.cache:'disk'` when read from the file).
    pub async fn read(self: &Arc<Self>, req: &Value) -> Result<Value, String> {
        self.read_as(req, false).await
    }
    /// `read` for the page channel: a memory hit goes out as the stored JSON text, unparsed (`ipc::raw_json`).
    pub async fn read_for_page(self: &Arc<Self>, req: &Value) -> Result<Value, String> {
        self.read_as(req, true).await
    }
    /// `compass:history-batch` (window-manager.cjs): an array of requests -> an array, same order, of what `compass:history`
    /// answers for each one (`{ok:true,data}` / `{ok:false,error:{message}}`), so one bad symbol does not fail the rest.
    /// A non-array argument gives `[]`; a falsy item reads as `{}` (the single channel's `payload||{}`). Items run in parallel
    /// on the runtime (the JS `Promise.all`). The answer is JSON text (`ipc::raw_json`): memory hits go in unparsed;
    /// `ipc::ok_envelope` still parses and wraps the whole text when it holds a `{"$...` object, as for one item.
    pub async fn read_batch_for_page(self: &Arc<Self>, reqs: &Value) -> Value {
        let tasks: Vec<_> = reqs
            .as_array()
            .map(|a| a.as_slice())
            .unwrap_or_default()
            .iter()
            .map(|r| {
                let (me, r) = (self.clone(), if super::ui_common::falsy(r) { json!({}) } else { r.clone() });
                tauri::async_runtime::spawn(async move { me.read_for_page(&r).await })
            })
            .collect();
        let mut out = String::from("[");
        for (i, t) in tasks.into_iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            match t.await.unwrap_or_else(|e| Err(e.to_string())) {
                Ok(v) => {
                    out.push_str("{\"ok\":true,\"data\":");
                    match crate::ipc::raw_text(&v) {
                        Some(t) => out.push_str(t),
                        None => out.push_str(&v.to_string()),
                    }
                    out.push('}');
                }
                Err(m) => out.push_str(&json!({"ok": false, "error": {"message": m}}).to_string()),
            }
        }
        out.push(']');
        crate::ipc::raw_json(&out)
    }
    async fn read_as(self: &Arc<Self>, req: &Value, raw: bool) -> Result<Value, String> {
        let symbol = req.get("symbol").filter(|v| super::market_common::truthy(v)).map(js_string).unwrap_or_default().to_uppercase();
        if !valid_symbol(&symbol) {
            return Err(super::main_locale::t("en103.main.compassHist.code", &[]));
        }
        let limit = super::history_store::js_number(req.get("limit"));
        let limit = if limit.is_nan() || limit == 0.0 { 360.0 } else { limit }.min(2000.0).max(1.0);
        let reference: Vec<Value> = req.get("referenceDates").and_then(|v| v.as_array()).cloned().unwrap_or_default().into_iter().filter(|d| is_day(&js_string(d))).collect();
        let reference = reference[reference.len().saturating_sub(360)..].to_vec();
        let fingerprint = history_fingerprint(&self.user_data, &self.engine, &symbol, limit, &reference).await;
        let key = format!("{symbol}|{fingerprint}");
        let hit = self.memory.lock().unwrap().get(&key);
        if let Some(t) = hit {
            if raw {
                return Ok(crate::ipc::raw_json(&t));
            }
            if let Ok(v) = serde_json::from_str::<Value>(&t) {
                return Ok(v);
            }
        }
        let task = {
            let mut p = self.pending.lock().unwrap();
            match p.get(&key) {
                Some(t) => t.clone(),
                None => {
                    let me = self.clone();
                    let (req, key2) = (req.clone(), key.clone());
                    let h = tauri::async_runtime::spawn(async move { me.compute(req, symbol, limit, reference, fingerprint, key2).await });
                    let t: SharedRes = async move { h.await.unwrap_or_else(|e| Err(e.to_string())) }.boxed().shared();
                    p.insert(key.clone(), t.clone());
                    t
                }
            }
        };
        let r = task.clone().await;
        let mut p = self.pending.lock().unwrap();
        if p.get(&key).is_some_and(|t| t.ptr_eq(&task)) {
            p.remove(&key);
        }
        r
    }
    async fn compute(self: Arc<Self>, req: Value, symbol: String, limit: f64, reference: Vec<Value>, fingerprint: String, key: String) -> Result<Value, String> {
        let file = self.dir.join(format!("{symbol}.json.gz"));
        let saved = tokio::fs::read(&file).await.ok().and_then(|b| gunzip_max(&b, 2 * 1024 * 1024)).and_then(|b| serde_json::from_slice::<Value>(&b).ok());
        if let Some(s) = saved {
            if s["version"] == json!(1) && s["fingerprint"] == json!(fingerprint) && s["result"]["candles"].is_array() {
                let mut result = s["result"].clone();
                let mut local = result.get("local").and_then(|l| l.as_object()).cloned().unwrap_or_default();
                local.insert("cache".into(), json!("disk"));
                result["local"] = Value::Object(local);
                {
                    // the JS left this path uncapped; capping it changes only what stays in memory
                    let mut m = self.memory.lock().unwrap();
                    m.set(&key, result.to_string().into());
                    while m.len() > 700 {
                        m.drop_first();
                    }
                }
                return Ok(result);
            }
        }
        let mut q = req.as_object().cloned().unwrap_or_default();
        q.insert("symbol".into(), json!(symbol));
        q.insert("limit".into(), num(limit));
        q.insert("referenceDates".into(), Value::Array(reference));
        let result = self.engine.get_daily(&Value::Object(q)).await?;
        {
            let mut m = self.memory.lock().unwrap();
            m.set(&key, result.to_string().into());
            while m.len() > 700 {
                m.drop_first();
            }
        }
        let text = js_stringify(&json!({"version": 1, "fingerprint": fingerprint, "result": result}));
        let dir = self.dir.clone();
        let _ = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            let mut rnd = [0u8; 16];
            let _ = getrandom::getrandom(&mut rnd);
            let temp = PathBuf::from(format!("{}.{}.tmp", file.to_string_lossy(), hex(&rnd)));
            std::fs::create_dir_all(&dir)?;
            let mut enc = GzEncoder::new(vec![], Compression::new(1));
            enc.write_all(text.as_bytes())?;
            std::fs::write(&temp, enc.finish()?)?;
            std::fs::rename(&temp, &file)
        })
        .await;
        Ok(result)
    }
}
fn is_day(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 10 && b[4] == b'-' && b[7] == b'-' && b.iter().enumerate().all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit())
}

pub fn register(r: &mut crate::ipc::Router, ctx: &Arc<crate::ipc::Ctx>) {
    if !super::ui_common::harness(ctx) {
        return;
    }
    // `__test:hubmd:compass` [userData, req] / [userData, req, 'fingerprint'] / [userData, reqs, 'batch' | 'fresh-batch']
    static READERS: OnceLock<Mutex<HashMap<String, Arc<CompassHistory>>>> = OnceLock::new();
    r.handle("__test:hubmd:compass", |c| async move {
        let ud = js_string(&super::market_common::arg(&c, 0));
        let req = super::market_common::arg(&c, 1);
        let mode = js_string(&super::market_common::arg(&c, 2));
        let fresh = mode == "fresh" || mode == "fresh-batch";
        let rd = {
            let mut m = READERS.get_or_init(Default::default).lock().unwrap();
            if fresh {
                m.remove(&ud);
            }
            m.entry(ud.clone()).or_insert_with(|| CompassHistory::new(Engine::new(PathBuf::from(&ud)))).clone()
        };
        let res = if super::market_common::arg(&c, 2) == "fingerprint" {
            let refs: Vec<Value> = req["referenceDates"].as_array().cloned().unwrap_or_default();
            Ok(json!(history_fingerprint(&rd.user_data, &rd.engine, &js_string(&req["symbol"]), req["limit"].as_f64().unwrap_or(360.0), &refs).await))
        } else if mode == "batch" || mode == "fresh-batch" {
            // [userData, reqs, 'batch' | 'fresh-batch']: what `compass:history-batch` sends, parsed
            let v = rd.read_batch_for_page(&req).await;
            Ok(crate::ipc::raw_text(&v).and_then(|t| serde_json::from_str(t).ok()).unwrap_or(v))
        } else {
            rd.read(&req).await
        };
        Ok(super::market_common::envelope(res))
    });
}
