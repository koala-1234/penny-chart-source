//! Port of the `stock-news.cjs` glue (`rust-host/proxy/stock-news.cjs`): `news:get` on top of `penny_core::stock_news`
//! (RSS download, parsing, caches, 4-at-once limit) and `news:open` (https links of the known news hosts only).
//! Differences: `new URL()` failures carry the `url` crate's parse, the message is Node's "Invalid URL" for every failure;
//! the harness has no browser, so `news:open` only validates there.
use super::main_locale::l;
use super::market_common::{fail, local_offset_min, msgs_json, ok, open_external};
use crate::ipc::{Ctx, Router};
use penny_core::stock_news::{Ctx as NewsCtx, News, SOURCES};
use serde_json::{json, Value};
use std::sync::{Arc, OnceLock};

static SVC: OnceLock<Arc<News>> = OnceLock::new();
const KEYS: [&str; 3] = ["ui.5156077fb811", "ui.f73bd1f0d0ee", "ui.59165e8bb1ef"];

fn name_of(id: &str) -> String {
    match id {
        "fj" => "FinancialJuice".into(),
        "cnbc" => l("ui.2c661a093442"),
        "hk" => l("ui.db3ad089c383"),
        _ => l(&format!("newsSrc.{id}")),
    }
}

/// The per-call context the proxy built: localized source names, messages, machine UTC offset.
fn news_ctx() -> NewsCtx {
    let names: serde_json::Map<String, Value> = SOURCES.iter().map(|s| (s.id.to_string(), Value::String(name_of(s.id)))).collect();
    let msgs: Value = serde_json::from_str(&msgs_json(&KEYS)).unwrap_or(Value::Null);
    NewsCtx::parse(&json!({"names": names, "msgs": msgs, "off": local_offset_min()}).to_string())
}

/// Government pages the home tab's overseas news list may cite (the publisher's official feeds).
const OFFICIAL_HOSTS: [&str; 6] = ["www.war.gov", "www.fda.gov", "www.whitehouse.gov", "www.federalreserve.gov", "www.cisa.gov", "www.federalregister.gov"];

fn open_host(host: &str) -> bool {
    host == "news.google.com" || OFFICIAL_HOSTS.contains(&host) || SOURCES.iter().any(|s| s.hosts.iter().any(|h| host == *h || host == h.strip_prefix("www.").unwrap_or(h)))
}

pub fn service() -> Option<Arc<News>> {
    SVC.get().cloned()
}

pub fn register(r: &mut Router, ctx: &Arc<Ctx>) {
    r.handle("news:open", |c| async move {
        let raw = c.arg(0).clone();
        let text = crate::jsutil::js_string(&crate::ipc::unwrap(raw.clone()));
        let text = if crate::ipc::is_undef(&raw) || c.args.is_empty() { "undefined".to_string() } else { text };
        let u = match url::Url::parse(&text) {
            Ok(u) => u,
            Err(_) => return Ok(fail("Invalid URL")),
        };
        if u.scheme() != "https" || !open_host(u.host_str().unwrap_or("")) {
            return Ok(fail(l("ui.8801b7f15978")));
        }
        Ok(match open_external(&c.ctx, u.as_str()) {
            Ok(()) => json!({"ok": true}),
            Err(e) => fail(e),
        })
    });
    let svc = SVC.get_or_init(|| Arc::new(News::new(&ctx.user_data))).clone();
    r.handle("news:get", move |c| {
        let svc = svc.clone();
        async move {
            // api.get(p): JSON.stringify(p===undefined?{}:p)
            let raw = c.args.first().cloned().unwrap_or(crate::ipc::undef());
            let p = if crate::ipc::is_undef(&raw) { json!({}) } else { crate::ipc::unwrap(raw) };
            Ok(match svc.get(&news_ctx(), &p).await {
                Ok(v) => ok(v),
                Err(e) => fail(e),
            })
        }
    });
}
