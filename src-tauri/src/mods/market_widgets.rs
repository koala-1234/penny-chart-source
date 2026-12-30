//! Port of the `market-widgets.cjs` glue (`rust-host/proxy/market-widgets.cjs`) and of the market channels main.cjs
//! registers itself around it: `widgets:catalog`, `widgets:chart`, `widgets:quotes`, `widgets:feedDelay` and
//! `indicator:source` (the shipped source of the app's own indicators, fixed list, read from <root>/renderer).
//! Quotes, history and feed delay are `penny_core::market_widgets`; the Treasury rows it asks for (`@@NEED:<id>`) are
//! answered with desk-services' `macroSeries(id, userData)` (Rust too) and the call repeated, as the proxy did.
//! The catalog: the static entries' names / units are resolved once at first use (the JS built them when the module
//! loaded); the macro-world.json names follow the current language on every use (getters in the JS).
use super::main_locale::{l, language};
use super::market_common::{arg, fail, msgs_json, ok, or_obj};
use crate::ipc::{Ctx, Router};
use penny_core::market_widgets::{self as core, JsErr, Macros, MarketWidgets};
use serde_json::{json, Map, Value};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

const STRINGS: [&str; 20] = [
    "ui.0a4b21d47e90", "ui.33b48f6af9ee", "ui.3cd45a83e0e2", "ui.68388dfda389", "ui.7061faacf3ab", "ui.721bc35ab895", "ui.87de98572be6",
    "ui.8858cde4c0dd", "ui.8d0d9d15ed3a", "ui.afb4329ecd29", "ui.b3cee23f788a", "ui.b5ef6287be4d", "ui.bb4c4faa4957", "ui.cf9244a8ef9b",
    "ui.d16faacebac3", "ui.d1ed5bf5772a", "ui.d3ac8b195995", "ui.db5fcfb807d7", "ui.e40cf9c9af1c", "ui.fbb9a6f83e6c",
];
/// The literal part of CATALOG; "@L:<key>" = `L(key)` at module load.
const STATIC_CATALOG: &str = r#"{"VIX":{"name":"VIX","symbol":"^VIX","unit":"index"},"GOLD":{"name":"@L:ui.cf5632c7ab52","symbol":"GC=F","close17":1,"unit":"@L:ui.17561df3f838"},"SILVER":{"name":"@L:ui.38d20ff5c827","symbol":"SI=F","close17":1,"unit":"@L:ui.17561df3f838"},"COPPER":{"name":"@L:ui.7f43f859f32f","symbol":"HG=F","unit":"@L:ui.17561df3f838"},"OIL":{"name":"@L:ui.17d21ee3827f","symbol":"CL=F","unit":"@L:ui.17561df3f838"},"BRENT":{"name":"@L:ui.7679d0e2e6fd","symbol":"BZ=F","unit":"@L:ui.17561df3f838"},"US5Y":{"name":"@L:ui.4c0174d38048","macro":"US5Y","unit":"%","quoteCnbc":"US5Y","cnbcClose":"ny"},"US10Y":{"name":"@L:ui.ea96cf7a3355","macro":"US10Y","unit":"%","quoteCnbc":"US10Y","cnbcClose":"ny"},"US30Y":{"name":"@L:ui.b9dd29ee2a33","macro":"US30Y","unit":"%","quoteCnbc":"US30Y","cnbcClose":"ny"},"JP5Y":{"name":"@L:ui.b4a1d9e6e276","jp":5,"unit":"%","quoteCnbc":"JP5Y","cnbcClose":"tokyo"},"JP10Y":{"name":"@L:ui.7db01cfb1164","jp":10,"unit":"%","quoteCnbc":"JP10Y","cnbcClose":"tokyo"},"JP30Y":{"name":"@L:ui.7c587c6685f8","jp":30,"unit":"%","quoteCnbc":"JP30Y","cnbcClose":"tokyo"},"KR5Y":{"name":"@L:ui.e613eaa3bb51","kr":"05","unit":"%","quoteCnbc":"KR5Y","cnbcClose":"asia"},"KR10Y":{"name":"@L:ui.5bd185a2a9c4","kr":"10","unit":"%","quoteCnbc":"KR10Y","cnbcClose":"asia"},"KR30Y":{"name":"@L:ui.ac5bafa5ae58","kr":"30","unit":"%"},"ES":{"name":"@L:macro.ES","symbol":"ES=F","unit":"pt"},"NQ":{"name":"@L:macro.NQ","symbol":"NQ=F","unit":"pt"},"RTY":{"name":"@L:macro.RTY","symbol":"RTY=F","unit":"pt"},"YM":{"name":"@L:macro.YM","symbol":"YM=F","unit":"pt"},"DXY":{"name":"@L:macro.DXY","symbol":"DX-Y.NYB","unit":"index"},"USDKRW":{"name":"@L:macro.USDKRW","symbol":"KRW=X","unit":"KRW"},"USDJPY":{"name":"@L:macro.USDJPY","symbol":"JPY=X","unit":"JPY"},"US2Y":{"name":"@L:macro.US2Y","treasury":"US2Y","unit":"%","quoteCnbc":"US2Y","cnbcClose":"ny"},"US10Y2Y":{"name":"@L:macro.US10Y2Y","treasury":"US10Y2Y","unit":"%p"},"NATGAS":{"name":"@L:macro.NATGAS","symbol":"NG=F","unit":"@L:ui.17561df3f838"},"BTC":{"name":"@L:macro.BTC","symbol":"BTC-USD","unit":"USD","utc0":1},"ETH":{"name":"@L:macro.ETH","symbol":"ETH-USD","unit":"USD","utc0":1},"SOL":{"name":"@L:macro.SOL","symbol":"SOL-USD","unit":"USD","utc0":1},"NDX":{"name":"@L:macro.NDX","symbol":"^NDX","unit":"index"},"XSP":{"name":"@L:macro.XSP","symbol":"^XSP","unit":"index"},"USDTWD":{"name":"@L:macro.USDTWD","symbol":"TWD=X","unit":"TWD"},"MOVE":{"name":"@L:macro.MOVE","symbol":"^MOVE","unit":"index"},"TA35":{"name":"@L:macro.TA35","symbol":"TA35.TA","unit":"index"},"GB30Y":{"name":"@L:macro.GB30Y","cnbc":"GB30Y-GB","unit":"%"}}"#;

const INDICATOR_FILES: [&str; 6] = [
    "rs-line.mjs", "ma-bundle.mjs", "volume-profile.mjs", "compare-line.mjs", "coin-flow-indicator.mjs", "cot-indicator.mjs",
];

struct World {
    id: String,
    ko: Value,
    en: Value,
    rest: Map<String, Value>,
}
struct Cat {
    fixed: Map<String, Value>,
    world: Vec<World>,
}
static CAT: OnceLock<Cat> = OnceLock::new();

fn resolve(v: Value) -> Value {
    match v {
        Value::String(s) if s.starts_with("@L:") => Value::String(l(&s[3..])),
        Value::Object(o) => Value::Object(o.into_iter().map(|(k, x)| (k, resolve(x))).collect()),
        x => x,
    }
}
fn cat(root: &std::path::Path) -> &'static Cat {
    CAT.get_or_init(|| {
        let fixed = match resolve(serde_json::from_str(STATIC_CATALOG).unwrap_or(Value::Null)) {
            Value::Object(o) => o,
            _ => Map::new(),
        };
        let items = std::fs::read(root.join("macro-world.json")).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok());
        let mut world = Vec::new();
        for x in items.as_ref().and_then(|v| v.get("items")).and_then(|i| i.as_array()).map(|a| a.as_slice()).unwrap_or(&[]) {
            let id = x.get("id").map(crate::jsutil::js_string).unwrap_or_else(|| "undefined".into());
            if fixed.contains_key(&id) || world.iter().any(|w: &World| w.id == id) {
                continue;
            }
            // {get name(){..}, symbol:x.y, unit:x.unit, group:x.g, aka:x.aka||[], world:1, ...(utc0), ...(quoteOnly)}
            let mut rest = Map::new();
            for (k, src) in [("symbol", "y"), ("unit", "unit"), ("group", "g")] {
                if let Some(v) = x.get(src) {
                    rest.insert(k.into(), v.clone());
                }
            }
            // 4.1.0: a FRED series is a published-once series like the Treasury ones; `run` below answers it from fred.rs
            if let Some(f) = x.get("fred").and_then(|v| v.as_str()) {
                rest.insert("treasury".into(), json!(format!("FRED:{f}:{}", x.get("fu").and_then(|v| v.as_str()).unwrap_or("lin"))));
            }
            let aka = x.get("aka").filter(|a| super::market_common::truthy(a)).cloned().unwrap_or(json!([]));
            rest.insert("aka".into(), aka);
            rest.insert("world".into(), json!(1));
            if x.get("utc0").is_some_and(super::market_common::truthy) {
                rest.insert("utc0".into(), json!(1));
            }
            if x.get("quote").is_some_and(super::market_common::truthy) {
                rest.insert("quoteOnly".into(), json!(1));
            }
            world.push(World { id, ko: x.get("ko").cloned().unwrap_or(Value::Null), en: x.get("en").cloned().unwrap_or(Value::Null), rest });
        }
        Cat { fixed, world }
    })
}
/// `CATALOG` as JSON.stringify saw it (world names in the current language).
fn catalog(root: &std::path::Path) -> Map<String, Value> {
    let c = cat(root);
    let en = language() == "en";
    let mut out = c.fixed.clone();
    for w in &c.world {
        let mut m = Map::new();
        let name = if en { &w.en } else { &w.ko };
        if !name.is_null() {
            m.insert("name".into(), name.clone());
        }
        for (k, v) in &w.rest {
            m.insert(k.clone(), v.clone());
        }
        out.insert(w.id.clone(), Value::Object(m));
    }
    out
}

struct Widgets {
    core: MarketWidgets,
    root: PathBuf,
    user_data: PathBuf,
    lang: Mutex<Option<String>>,
}
static SVC: OnceLock<Arc<Widgets>> = OnceLock::new();

impl Widgets {
    fn prepare(&self) {
        core::set_strings(&msgs_json(&STRINGS));
        let lang = language().to_string();
        let mut g = self.lang.lock().unwrap();
        if g.as_deref() != Some(&lang) {
            core::set_catalog(&Value::Object(catalog(&self.root)).to_string(), &lang);
            *g = Some(lang);
        }
    }
    /// run a core call; whenever it asks for a Treasury series, fetch it (desk-services) and run it again
    async fn run<F, Fut>(&self, op: F) -> Result<Value, JsErr>
    where
        F: Fn(Macros) -> Fut,
        Fut: std::future::Future<Output = Result<Value, JsErr>>,
    {
        let mut have = Map::new();
        loop {
            match op(Macros::parse(true, &Value::Object(have.clone()).to_string())).await {
                Ok(v) => return Ok(v),
                Err(e) => {
                    let Some(id) = e.message.strip_prefix("@@NEED:").map(String::from) else { return Err(e) };
                    if have.contains_key(&id) {
                        return Err(e);
                    }
                    let ans = if id.starts_with("FRED:") {
                        match super::fred::series(&id).await {
                            Ok(v) => json!({"ok": v}),
                            Err(x) => json!({"err": x}),
                        }
                    } else {
                        match super::desk_services::macro_series(&id, &self.user_data, 750.0, false).await {
                            Ok(v) => json!({"ok": v}),
                            Err(x) => json!({"err": x.message}),
                        }
                    };
                    have.insert(id, ans);
                }
            }
        }
    }
    async fn history(&self, a: &Value) -> Result<Value, JsErr> {
        self.prepare();
        self.run(|m| async move { self.core.history(a, &m).await }).await
    }
    async fn feed_delay(&self, a: &Value) -> Result<Value, JsErr> {
        self.prepare();
        self.core.feed_delay(a).await
    }
    async fn quotes(&self, ids: &Value) -> Result<Value, JsErr> {
        self.prepare();
        MarketWidgets::validate(ids)?;
        let mut seen: Vec<String> = Vec::new();
        for x in ids.as_array().map(|a| a.as_slice()).unwrap_or(&[]) {
            let s = crate::jsutil::js_string(x);
            if !seen.contains(&s) {
                seen.push(s);
            }
        }
        let mut rows = Vec::new();
        for q in seen {
            let q = &q;
            rows.push(self.run(|m| async move { self.core.quote(q, &m).await }).await?);
        }
        Ok(Value::Array(rows))
    }
}

fn service(ctx: &Ctx) -> Arc<Widgets> {
    SVC.get_or_init(|| Arc::new(Widgets { core: MarketWidgets::new(ctx.user_data.clone()), root: ctx.root.clone(), user_data: ctx.user_data.clone(), lang: Mutex::new(None) }))
        .clone()
}
fn env(r: Result<Value, JsErr>) -> Value {
    match r {
        Ok(v) => ok(v),
        Err(e) => fail(e.message),
    }
}

pub fn register(r: &mut Router, ctx: &Arc<Ctx>) {
    let svc = service(ctx);
    // resolve the load-time names now, like the JS module did at start
    let _ = cat(&ctx.root);
    let s = svc.clone();
    r.handle("widgets:catalog", move |_c| {
        let s = s.clone();
        async move {
            let rows: Vec<Value> = catalog(&s.root)
                .into_iter()
                .map(|(id, v)| {
                    let mut m = Map::new();
                    m.insert("id".into(), Value::String(id));
                    for k in ["name", "unit", "group", "aka"] {
                        if let Some(x) = v.get(k) {
                            m.insert(k.into(), x.clone());
                        }
                    }
                    m.insert("world".into(), json!(v.get("world").is_some_and(super::market_common::truthy)));
                    m.insert("quote".into(), json!(v.get("quoteOnly").is_some_and(super::market_common::truthy)));
                    Value::Object(m)
                })
                .collect();
            Ok(ok(Value::Array(rows)))
        }
    });
    r.handle("indicator:source", |c| async move {
        let file = arg(&c, 0);
        let Some(name) = file.as_str().filter(|f| INDICATOR_FILES.contains(f)) else {
            return Ok(json!({"ok": false, "error": {"message": "not allowed"}}));
        };
        let p = c.ctx.root.join("renderer").join(name);
        Ok(match tokio::fs::read(&p).await {
            Ok(b) => ok(Value::String(String::from_utf8_lossy(&b).into_owned())),
            Err(e) => fail(e.to_string()),
        })
    });
    let s = svc.clone();
    r.handle("widgets:feedDelay", move |c| {
        let s = s.clone();
        async move { Ok(env(s.feed_delay(&or_obj(arg(&c, 0))).await)) }
    });
    let s = svc.clone();
    r.handle("widgets:chart", move |c| {
        let s = s.clone();
        async move { Ok(env(s.history(&or_obj(arg(&c, 0))).await)) }
    });
    let s = svc;
    r.handle("widgets:quotes", move |c| {
        let s = s.clone();
        async move {
            // p.ids: undefined / null payloads throw the TypeError of the property read
            let raw = c.args.first().cloned().unwrap_or(crate::ipc::undef());
            if crate::ipc::is_undef(&raw) {
                return Ok(fail("Cannot read properties of undefined (reading 'ids')"));
            }
            let p = crate::ipc::unwrap(raw);
            if p.is_null() {
                return Ok(fail("Cannot read properties of null (reading 'ids')"));
            }
            Ok(env(s.quotes(p.get("ids").unwrap_or(&Value::Null)).await))
        }
    });
}
