//! Port of `screener-window.cjs`: the screener window (frameless, renderer/screener.html through safe-load) and its channels
//! `research:results`, `screener:send-panels|open|context|groups|bookmark|ai|symbol-ai|ai-stop|chart` (`{ok,data}`; only the
//! screener window and the main window may call them, `screener:open` anyone) and `screener:ai-forward` (send, main window
//! -> `screener:ai-event` to the screener). File `<userData>/research-results.json` (same bytes, .tmp + rename).
//! [`open`] = `app.openalgoScreener.open(preset)` for other modules (AI run_screener tool).
use super::win_common as wc;
use crate::ipc::{Ctx, Router};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

static WIN: Mutex<Option<u64>> = Mutex::new(None);
fn win(ctx: &Ctx) -> Option<u64> {
    let w = *WIN.lock().unwrap();
    w.filter(|w| wc::alive(ctx, *w))
}
fn root_or(ctx: &Ctx, key: &str) -> Result<u64, String> {
    wc::root().filter(|r| wc::alive(ctx, *r)).ok_or_else(|| wc::l(key))
}

/// research-snapshot `normalizeSnapshot(input)` (rust-core), with the proxy's zone of `createdAt`.
pub fn normalize(input: &Value) -> Result<Value, String> {
    if input.is_null() {
        return Err("Cannot read properties of null (reading 'createdAt')".into());
    }
    let at = match input.get("createdAt") {
        Some(v @ Value::String(_)) => {
            let ms = super::history_store::date_parse(Some(v));
            if ms.is_finite() {
                jiff::Timestamp::from_millisecond(ms as i64)
                    .map(|t| (jiff::tz::TimeZone::system().to_offset(t).seconds() / 60) as i64)
                    .unwrap_or(0)
            } else {
                0
            }
        }
        _ => 0,
    };
    let keys = ["en103.main.snapshot.range", "en103.main.snapshot.check", "en103.main.snapshot.name", "en103.main.snapshot.big"];
    let msgs = penny_core::research_snapshot::msgs(&super::market_common::msgs_json(&keys));
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0);
    // JSON.stringify(input) first: undefined members fall away
    let input = crate::ipc::unwrap(input.clone());
    penny_core::research_snapshot::normalize_snapshot(&input, &msgs, at, now)
}

fn packs() -> Value {
    Value::Array(
        super::history_packs::packs()
            .iter()
            .filter(|p| ["sp500", "nasdaq100", "dow30"].contains(&p.get("id").and_then(|v| v.as_str()).unwrap_or("")))
            .map(|p| json!({"id": p.get("id"), "name": p.get("name"), "asOf": p.get("asOf"), "symbols": p.get("symbols")}))
            .collect(),
    )
}

/// `open(preset)` -> opened
pub async fn open(ctx: &Arc<Ctx>, preset: Option<Value>) -> bool {
    let send = |ctx: &Ctx, w: u64| {
        if let Some(p) = preset.as_ref().filter(|p| p.is_object() || p.is_array()) {
            wc::send(ctx, w, "screener:apply", vec![p.clone()]);
        }
    };
    if let Some(w) = win(ctx) {
        wc::restore(ctx, w);
        wc::show(ctx, w);
        wc::focus(ctx, w);
        send(ctx, w);
        return true;
    }
    let id = wc::alloc_id();
    let o = wc::obj(vec![
        ("width", json!(1560)),
        ("height", json!(900)),
        ("minWidth", json!(800)),
        ("minHeight", json!(600)),
        ("title", json!(format!("Penny Chart {}{}", ctx.version, wc::l("ui.120ddd572550")))),
        ("backgroundColor", json!("#141414")),
    ]);
    let mut o = wc::spread(o, &super::frameless::options("#141414"));
    o.insert("webPreferences".into(), json!({"preload": "preload.cjs", "nodeIntegration": false, "contextIsolation": true, "sandbox": true}));
    wc::create(ctx, id, &Value::Object(o), json!({"popups": false}));
    super::frameless::attach(ctx, id, "#141414");
    wc::attach_toss(ctx, id);
    wc::attach_broker(ctx, id);
    *WIN.lock().unwrap() = Some(id);
    wc::on(id, "closed", move |_| {
        let mut g = WIN.lock().unwrap();
        if *g == Some(id) {
            *g = None;
        }
    });
    if !super::safe_load::load_page(ctx, id, "renderer/screener.html", &wc::l("ui.f9a9fbdeb314")).await {
        let mut g = WIN.lock().unwrap();
        if *g == Some(id) {
            *g = None;
        }
        return false;
    }
    send(ctx, id);
    true
}
/// `get window()`
pub fn window(ctx: &Ctx) -> Option<u64> {
    win(ctx)
}

fn upper(s: &str) -> String {
    s.to_uppercase()
}
fn re(s: &str, max: usize, lower: bool) -> bool {
    let n = s.chars().count();
    (1..=max).contains(&n) && s.chars().all(|c| c.is_ascii_digit() || c.is_ascii_uppercase() || (lower && c.is_ascii_lowercase()) || c == '.' || c == '-')
}

async fn run(ctx: &Arc<Ctx>, name: &str, sender: u64, p: Value) -> Result<Option<Value>, String> {
    let js = |v: &Value| crate::jsutil::js_string(v);
    let d = |k: &str| -> Result<Option<Value>, String> {
        if p.is_null() {
            Err(wc::destructure_err(k, &p))
        } else {
            Ok(wc::field(&p, k).cloned())
        }
    };
    match name {
        "research:results" => {
            let f = ctx.user_data.join("research-results.json");
            let v = std::fs::read_to_string(&f).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok());
            Ok(Some(v.and_then(|v| normalize(&v).ok()).unwrap_or(Value::Null)))
        }
        "screener:send-panels" => {
            let data = normalize(&p)?;
            let root = root_or(ctx, "ui.94a37bbaf1da")?;
            let result = wc::eval(ctx, root, &format!("window.researchWorkspace.receive({})", wc::jstr(Some(&data)))).await?;
            let file = ctx.user_data.join("research-results.json");
            super::market_common::write_replace(&file, wc::jstr(Some(&data)).as_bytes())?;
            if let Some(w) = win(ctx).filter(|w| *w == sender) {
                wc::hide(ctx, w);
            }
            wc::restore(ctx, root);
            wc::show(ctx, root);
            wc::focus(ctx, root);
            Ok(Some(result))
        }
        "screener:open" => {
            let keys = match &p {
                Value::Object(o) => o.len(),
                Value::Array(a) => a.len(),
                Value::String(s) => crate::jsutil::len16(s),
                _ => 0,
            };
            Ok(Some(json!(open(ctx, if keys > 0 { Some(p.clone()) } else { None }).await)))
        }
        "screener:context" => {
            let root = wc::root().unwrap_or(0);
            let provider = wc::eval(ctx, root, "document.querySelector('#mode').value").await?;
            Ok(Some(json!({"packs": packs(), "provider": provider})))
        }
        "screener:groups" => {
            if !wc::root_alive(ctx) {
                return Ok(Some(json!({"names": {}})));
            }
            Ok(Some(wc::eval(ctx, wc::root().unwrap_or(0), "({names:window.desk?.getWatch?.().names||{},active:window.desk?.activeGroups?.()||null})").await?))
        }
        "screener:bookmark" => {
            let symbols = d("symbols")?;
            let color = d("color")?;
            let list: Vec<Value> = symbols
                .as_ref()
                .and_then(|v| v.as_array())
                .map(|a| a.iter().map(|s| upper(&js(s))).filter(|s| re(s, 20, false)).take(500).map(Value::String).collect())
                .unwrap_or_default();
            if list.is_empty() {
                return Err(wc::l("ui.6417a66646b8"));
            }
            let colors = ["red", "orange", "yellow", "green", "blue", "purple", "teal", "pink", "none", "crypto", "macro"];
            if !color.as_ref().and_then(|c| c.as_str()).is_some_and(|c| colors.contains(&c)) {
                return Err(wc::l("ui.a23296ab1ef7"));
            }
            let root = root_or(ctx, "ui.6cdbd1ebaadc")?;
            Ok(Some(wc::eval(ctx, root, &format!("window.desk.bookmarkMany({},{})", wc::jstr(Some(&Value::Array(list))), wc::jstr(color.as_ref()))).await?))
        }
        "screener:ai" => {
            let text = d("text")?;
            let (engine, model, context) = (d("engine")?, d("model")?, d("context")?);
            let s_or = |v: &Option<Value>| if wc::truthy(v.as_ref()) { js(v.as_ref().unwrap()) } else { String::new() };
            let q = crate::jsutil::slice16(super::ui_common::js_trim(&s_or(&text)), 2000);
            if q.is_empty() {
                return Err(wc::l("ui.93aa9ef24b47"));
            }
            let root = root_or(ctx, "ui.6cdbd1ebaadc")?;
            let opts = json!({"engine": s_or(&engine), "model": s_or(&model), "context": crate::jsutil::slice16(&s_or(&context), 6000)});
            Ok(Some(wc::eval(ctx, root, &format!("window.screenerAiRun({},{})", wc::s(&q), wc::jstr(Some(&opts)))).await?))
        }
        "screener:symbol-ai" => {
            let symbol = d("symbol")?;
            let (name, preset) = (d("name")?, d("preset")?);
            let sym_s = if wc::truthy(symbol.as_ref()) { js(symbol.as_ref().unwrap()) } else { String::new() };
            if !re(&sym_s, 20, false) {
                return Err(wc::l("ui.cd949058546a"));
            }
            let root = root_or(ctx, "ui.6cdbd1ebaadc")?;
            let nm = if wc::truthy(name.as_ref()) { js(name.as_ref().unwrap()) } else { js(symbol.as_ref().unwrap()) };
            let pr = if wc::truthy(preset.as_ref()) { js(preset.as_ref().unwrap()) } else { String::new() };
            let ok = wc::eval(ctx, root, &format!("window.symbolAI?.ask({},{},{})", wc::jstr(symbol.as_ref()), wc::s(&crate::jsutil::slice16(&nm, 60)), wc::s(&pr))).await?;
            // the TradingAgents window opened on top: the main window must not cover it
            if pr != "tradingAgents" {
                wc::show(ctx, root);
                wc::focus(ctx, root);
            }
            Ok(Some(ok))
        }
        "screener:ai-stop" => {
            if !wc::root_alive(ctx) {
                return Ok(Some(json!(false)));
            }
            Ok(Some(wc::eval(ctx, wc::root().unwrap_or(0), "window.screenerAiStop?.()??false").await?))
        }
        "screener:chart" => {
            let symbol = d("symbol")?;
            let exchange = d("exchange")?;
            let sym_s = symbol.as_ref().map(js).unwrap_or_else(|| "undefined".into());
            if !re(&sym_s, 24, false) {
                return Err(wc::l("ui.cd949058546a"));
            }
            let root = root_or(ctx, "ui.94a37bbaf1da")?;
            let mut arg = serde_json::Map::new();
            arg.insert("symbol".into(), symbol.clone().unwrap_or(Value::Null));
            if let Some(e) = &exchange {
                arg.insert("exchange".into(), e.clone());
            }
            wc::eval(ctx, root, &format!("window.desktopUI.newTab().then(()=>window.openChartSymbol({}))", wc::jstr(Some(&Value::Object(arg))))).await?;
            wc::restore(ctx, root);
            wc::show(ctx, root);
            wc::focus(ctx, root);
            Ok(Some(json!({"opened": symbol})))
        }
        _ => Err("unknown".into()),
    }
}

const CHANNELS: [&str; 10] = [
    "research:results",
    "screener:send-panels",
    "screener:open",
    "screener:context",
    "screener:groups",
    "screener:bookmark",
    "screener:ai",
    "screener:symbol-ai",
    "screener:ai-stop",
    "screener:chart",
];

pub fn register(r: &mut Router, _ctx: &Arc<Ctx>) {
    for name in CHANNELS {
        r.handle(name, move |c| async move {
            let p = match c.args.first() {
                None => json!({}),
                Some(v) if crate::ipc::is_undef(v) => json!({}),
                Some(v) => crate::ipc::unwrap(v.clone()),
            };
            let allowed = name == "screener:open" || win(&c.ctx) == Some(c.win) || wc::root() == Some(c.win);
            let r = if allowed { run(&c.ctx, name, c.win, p).await } else { Err(wc::l("ui.01415dd3be4a")) };
            Ok(wc::envelope(r))
        });
    }
    r.on("screener:ai-forward", |c| async move {
        if wc::root() == Some(c.win) {
            if let Some(w) = win(&c.ctx) {
                wc::send(&c.ctx, w, "screener:ai-event", vec![wc::arg(&c, 0).unwrap_or(Value::Null)]);
            }
        }
        Ok(Value::Null)
    });
    // sidecar stand-in: app.openalgoScreener.open(preset)
    r.handle("__win:screener-open", |c| async move { Ok(json!(open(&c.ctx, wc::arg(&c, 0).filter(|v| !v.is_null())).await)) });
}
