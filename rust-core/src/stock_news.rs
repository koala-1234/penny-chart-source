//! Port of stock-news.cjs: public RSS headlines (no key) per source and Google News search per symbol.
//! Everything the .cjs does with regexes on the RSS text is done here by hand with the same match rules (leftmost, lazy, JS whitespace).
//! Source names are localized in JS and arrive in `Ctx::names`; so do the error texts. At most 4 downloads at once, each source asked again after
//! 5 minutes (forced: 20 s), the same request in flight is shared, and the on-disk copy (`news-cache/<id>.json`) is read only when no copy is in memory.
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::Mutex;

#[path = "fin_common.rs"]
mod fin;
use fin::*;

pub struct Source {
    pub id: &'static str,
    pub url: &'static str,
    pub hosts: &'static [&'static str],
    pub home: Option<&'static str>,
    pub on: bool,
    pub tz: Option<&'static str>,
    pub urgent: bool,
    pub https: bool,
}
const fn src(id: &'static str, url: &'static str, hosts: &'static [&'static str], home: Option<&'static str>, on: bool) -> Source {
    Source { id, url, hosts, home, on, tz: None, urgent: false, https: false }
}
/// the table of the JS file, same order
pub static SOURCES: [Source; 21] = [
    src("hk", "https://www.hankyung.com/feed/finance", &["www.hankyung.com"], Some("KR"), true),
    src("yna", "https://www.yna.co.kr/rss/economy.xml", &["www.yna.co.kr"], Some("KR"), true),
    src("mk", "https://www.mk.co.kr/rss/50200011/", &["www.mk.co.kr"], Some("KR"), true),
    Source { tz: Some("+09:00"), ..src("einfomax", "https://news.einfomax.co.kr/rss/allArticle.xml", &["news.einfomax.co.kr"], Some("KR"), true) },
    src("chosunbiz", "https://biz.chosun.com/arc/outboundfeeds/rss/?outputType=xml", &["biz.chosun.com"], Some("KR"), false),
    src("sedaily", "https://www.sedaily.com/rss/finance", &["www.sedaily.com"], Some("KR"), false),
    src("fnnews", "https://www.fnnews.com/rss/r20/fn_realnews_stock.xml", &["www.fnnews.com"], Some("KR"), false),
    Source { https: true, ..src("edaily", "http://rss.edaily.co.kr/stock_news.xml", &["www.edaily.co.kr"], Some("KR"), false) },
    src("newsis", "https://newsis.com/RSS/economy.xml", &["www.newsis.com", "newsis.com"], Some("KR"), false),
    src("cnbc", "https://www.cnbc.com/id/100003114/device/rss/rss.html", &["www.cnbc.com"], Some("US"), true),
    Source { urgent: true, ..src("fj", "https://www.financialjuice.com/feed.ashx?xy=rss", &["www.financialjuice.com"], None, true) },
    src("bloomberg", "https://feeds.bloomberg.com/markets/news.rss", &["www.bloomberg.com"], None, true),
    src("marketwatch", "https://feeds.content.dowjones.io/public/rss/mw_topstories", &["www.marketwatch.com"], Some("US"), true),
    src("cnbctech", "https://www.cnbc.com/id/19854910/device/rss/rss.html", &["www.cnbc.com"], Some("US"), false),
    src("ft", "https://www.ft.com/markets?format=rss", &["www.ft.com"], None, false),
    Source { tz: Some("+00:00"), ..src("investing", "https://www.investing.com/rss/news_25.rss", &["www.investing.com"], None, false) },
    src("nasdaq", "https://www.nasdaq.com/feed/rssoutbound?category=Markets", &["www.nasdaq.com"], Some("US"), false),
    src("seekingalpha", "https://seekingalpha.com/market_currents.xml", &["seekingalpha.com"], Some("US"), false),
    src("bbc", "https://feeds.bbci.co.uk/news/business/rss.xml", &["www.bbc.co.uk", "www.bbc.com"], None, false),
    src("coindesk", "https://www.coindesk.com/arc/outboundfeeds/rss/", &["www.coindesk.com"], None, false),
    src("fed", "https://www.federalreserve.gov/feeds/press_all.xml", &["www.federalreserve.gov"], Some("US"), false),
];
const SYMBOL_HOST: &str = "news.google.com";
const FRESH_MS: f64 = 300_000.0;
const FORCE_MS: f64 = 20_000.0;
const MAX_ITEMS: usize = 60;

pub fn by_id(id: &str) -> Option<&'static Source> {
    SOURCES.iter().find(|s| s.id == id)
}
/// 3.2.0 callers (ticker, sub-tab block) still ask by market
fn legacy(market: &str) -> Option<&'static str> {
    match market {
        "US" => Some("cnbc"),
        "KR" => Some("hk"),
        "FJ" => Some("fj"),
        _ => None,
    }
}
/// `skip` of the one source that has it (조선비즈: Japanese edition, entertainment and sports): /^\/(jp|en|cn|entertainment|sports)\//
fn skipped(source: &Source, path: &str) -> bool {
    source.id == "chosunbiz" && ["/jp/", "/en/", "/cn/", "/entertainment/", "/sports/"].iter().any(|p| path.starts_with(p))
}

pub struct Ctx {
    pub names: HashMap<String, String>,
    pub msgs: Msgs,
    /// machine UTC offset in minutes (zone-less feed dates are local time in V8)
    pub off: i64,
}
impl Ctx {
    pub fn parse(json: &str) -> Ctx {
        let v: Value = serde_json::from_str(json).unwrap_or(Value::Null);
        let to_map = |k: &str| -> HashMap<String, String> { g(&v, k).and_then(|o| o.as_object()).map(|o| o.iter().filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string()))).collect()).unwrap_or_default() };
        Ctx { names: to_map("names"), msgs: to_map("msgs"), off: g(&v, "off").and_then(|o| o.as_i64()).unwrap_or(0) }
    }
    fn m(&self, k: &str) -> String {
        m(&self.msgs, k)
    }
    fn name(&self, s: &Source) -> String {
        self.names.get(s.id).cloned().unwrap_or_else(|| s.id.to_string())
    }
}

// ---------------------------------------------------------------- text helpers (the regexes of the .cjs, by hand)
fn replace_cdata(s: &str) -> String {
    let (mut out, mut at) = (String::new(), 0);
    while let Some(p) = s[at..].find("<![CDATA[") {
        let start = at + p;
        let Some(e) = s[start + 9..].find("]]>") else { break };
        out.push_str(&s[at..start]);
        out.push_str(&s[start + 9..start + 9 + e]);
        at = start + 9 + e + 3;
    }
    out.push_str(&s[at..]);
    out
}
/// .replace(/<[^>]*>/g, '')
fn strip_tags(s: &str) -> String {
    let (mut out, mut at) = (String::new(), 0);
    while let Some(p) = s[at..].find('<') {
        let start = at + p;
        let Some(e) = s[start..].find('>') else { break };
        out.push_str(&s[at..start]);
        at = start + e + 1;
    }
    out.push_str(&s[at..]);
    out
}
/// &#123; / &#x1f; -> the character (code points above 0x10ffff vanish; a lone surrogate becomes U+FFFD, Rust strings cannot hold one)
fn numeric_entities(s: &str, hex: bool) -> String {
    let (mut out, mut at) = (String::new(), 0);
    let is_digit = |c: char| if hex { c.is_ascii_hexdigit() } else { c.is_ascii_digit() };
    while let Some(p) = s[at..].find("&#") {
        let start = at + p;
        let body = &s[start + 2..];
        let (mark, rest) = if hex { match body.chars().next() { Some('x') | Some('X') => (true, &body[1..]), _ => (false, body) } } else { (true, body) };
        let n = rest.chars().take_while(|c| is_digit(*c)).count();
        if mark && n > 0 && rest[n..].starts_with(';') {
            let code = u64::from_str_radix(&rest[..n], if hex { 16 } else { 10 }).unwrap_or(u64::MAX);
            out.push_str(&s[at..start]);
            if code <= 0x10ffff {
                out.push(char::from_u32(code as u32).unwrap_or('\u{fffd}'));
            }
            at = start + 2 + (if hex { 1 } else { 0 }) + n + 1;
        } else {
            out.push_str(&s[at..start + 2]);
            at = start + 2;
        }
    }
    out.push_str(&s[at..]);
    out
}
pub fn text(s: &str) -> String {
    let t = strip_tags(&replace_cdata(s));
    let t = t.replace("&amp;", "&").replace("&quot;", "\"").replace("&apos;", "'").replace("&lt;", "<").replace("&gt;", ">").replace("&nbsp;", " ");
    let t = numeric_entities(&numeric_entities(&t, false), true);
    js_trim(&t.replace("&amp;", "&").replace("&quot;", "\"")).to_string()
}
/// body.match(/<k(?:\s[^>]*)?>([\s\S]*?)<\/k>/)?.[1], run through text()
pub fn field_of(body: &str, k: &str) -> String {
    let open = format!("<{k}");
    let close = format!("</{k}>");
    let mut from = 0;
    while let Some(p) = body[from..].find(&open) {
        let s = from + p;
        let after = s + open.len();
        let rest = &body[after..];
        let gt = if rest.starts_with('>') { Some(after) } else if rest.chars().next().map_or(false, js_ws) { rest.find('>').map(|i| after + i) } else { None };
        if let Some(gt) = gt {
            if let Some(e) = body[gt + 1..].find(&close) {
                return text(&body[gt + 1..gt + 1 + e]);
            }
        }
        from = s + 1;
    }
    text("")
}
/// matchAll(/<item\b[^>]*>([\s\S]*?)<\/item>/g) bodies
fn items(xml: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut at = 0;
    while let Some(p) = xml[at..].find("<item") {
        let s = at + p;
        let after = s + 5;
        let word = xml[after..].chars().next().map_or(false, |c| c.is_ascii_alphanumeric() || c == '_');
        if word {
            at = s + 1;
            continue;
        }
        let Some(gt) = xml[after..].find('>').map(|i| after + i) else { break };
        let Some(e) = xml[gt + 1..].find("</item>") else { break };
        out.push(&xml[gt + 1..gt + 1 + e]);
        at = gt + 1 + e + 7;
    }
    out
}
/// whitespace runs -> one space (/\s+/g)
fn squeeze(s: &str) -> String {
    let (mut out, mut ws) = (String::new(), false);
    for c in s.chars() {
        if js_ws(c) {
            if !ws {
                out.push(' ');
            }
            ws = true;
        } else {
            ws = false;
            out.push(c);
        }
    }
    out
}

/// dates become ISO strings; "Tue,27 Oct 2026 …" (파이낸셜뉴스) and zone-less "2026-10-28 12:19:58" are repaired first
pub fn iso_date(raw: &str, tz: Option<&str>, off: i64) -> String {
    let mut s = js_trim(raw).to_string();
    let b = s.as_bytes();
    if b.len() > 4 && b[..3].iter().all(|c| c.is_ascii_alphabetic()) && b[3] == b',' && !s[4..].starts_with(js_ws) {
        s.insert(4, ' ');
    }
    if s.is_empty() {
        return String::new();
    }
    if let Some(tz) = tz {
        let b = s.as_bytes();
        let shaped = (b.len() == 16 || b.len() == 19)
            && b.iter().enumerate().all(|(i, c)| match i {
                4 | 7 => *c == b'-',
                10 => *c == b' ' || *c == b'T',
                13 | 16 => *c == b':',
                _ => c.is_ascii_digit(),
            });
        if shaped {
            s = format!("{}{tz}", s.replacen(' ', "T", 1));
        }
    }
    date_parse(&s, off).map(|ms| iso(ms as i64)).unwrap_or_default()
}

/// (hostname, pathname) of an https URL; None for anything `new URL()` would reject or that is not https
fn https_parts(url: &str) -> Option<(String, String)> {
    let u: String = url.trim_matches(|c: char| c <= ' ').chars().filter(|c| !matches!(c, '\t' | '\n' | '\r')).collect();
    let rest = u.get(..6).filter(|p| p.eq_ignore_ascii_case("https:")).map(|_| &u[6..])?;
    let rest = rest.trim_start_matches(|c| c == '/' || c == '\\');
    let end = rest.find(|c| matches!(c, '/' | '\\' | '?' | '#')).unwrap_or(rest.len());
    let auth = &rest[..end];
    let host_port = auth.rsplit('@').next().unwrap_or(auth);
    let host = host_port.split(':').next().unwrap_or("");
    if host.is_empty() {
        return None;
    }
    let tail = &rest[end..];
    let path_end = tail.find(|c| matches!(c, '?' | '#')).unwrap_or(tail.len());
    let path = tail[..path_end].replace('\\', "/");
    Some((host.to_ascii_lowercase(), if path.is_empty() { "/".into() } else { path }))
}

pub fn parse_source(xml: &str, source: &Source, ctx: &Ctx) -> Vec<Value> {
    let name = ctx.name(source);
    let mut out = Vec::new();
    for body in items(xml) {
        let mut url = field_of(body, "link");
        if source.https {
            if let Some(r) = url.strip_prefix("http://") {
                url = format!("https://{r}");
            }
        }
        let Some((host, path)) = https_parts(&url) else { continue };
        if !source.hosts.iter().any(|h| host == *h || host == h.strip_prefix("www.").unwrap_or(h)) || skipped(source, &path) {
            continue;
        }
        let title = slice_utf16(&squeeze(&field_of(body, "title")), 300);
        if title.is_empty() {
            continue;
        }
        let raw = { let d = field_of(body, "pubDate"); if d.is_empty() { field_of(body, "dc:date") } else { d } };
        out.push(json!({"title": title, "url": url, "published": iso_date(&raw, source.tz, ctx.off), "source": name, "sourceId": source.id}));
        if out.len() >= MAX_ITEMS {
            break;
        }
    }
    out
}

/// .toLowerCase().replace(/\.(com|co\.kr|net)\b|[^a-z0-9가-힣]/g, '')
fn loose(s: &str) -> String {
    let l = s.to_lowercase();
    let (mut out, mut at) = (String::new(), 0);
    while at < l.len() {
        let rest = &l[at..];
        let c = rest.chars().next().unwrap();
        if c == '.' {
            let hit = [".com", ".co.kr", ".net"].iter().find(|p| rest.starts_with(**p) && !rest[p.len()..].chars().next().map_or(false, |n| n.is_ascii_alphanumeric() || n == '_'));
            if let Some(p) = hit {
                at += p.len();
                continue;
            }
        }
        if c.is_ascii_lowercase() || c.is_ascii_digit() || ('가'..='힣').contains(&c) {
            out.push(c);
        }
        at += c.len_utf8();
    }
    out
}
/// Google News titles end with " - Publisher"; the publisher becomes the source and is cut from the title.
pub fn parse_symbol(xml: &str, off: i64) -> Vec<Value> {
    let _ = off;
    let mut out = Vec::new();
    for body in items(xml) {
        let url = field_of(body, "link");
        let publisher = field_of(body, "source");
        let mut title = field_of(body, "title");
        match https_parts(&url) {
            Some((h, _)) if h == SYMBOL_HOST => {}
            _ => continue,
        }
        // /\s[-|]\s([^-|]{2,60})$/ : the last " - " or " | " when what follows is 2..60 UTF-16 units
        let chars: Vec<(usize, char)> = title.char_indices().collect();
        let mut cut = None;
        for i in 0..chars.len().saturating_sub(2) {
            if js_ws(chars[i].1) && (chars[i + 1].1 == '-' || chars[i + 1].1 == '|') && js_ws(chars[i + 2].1) {
                let tail = &title[chars.get(i + 3).map_or(title.len(), |c| c.0)..];
                let units: usize = tail.chars().map(|c| c.len_utf16()).sum();
                if (2..=60).contains(&units) && !tail.contains(['-', '|']) {
                    cut = Some((chars[i].0, tail.to_string()));
                    break;
                }
            }
        }
        if let Some((idx, tail)) = cut {
            if !publisher.is_empty() && (loose(&tail).contains(&loose(&publisher)) || loose(&publisher).contains(&loose(&tail))) {
                title = js_trim(&title[..idx]).to_string();
            }
        }
        let title = slice_utf16(&title, 300);
        if title.is_empty() {
            continue;
        }
        out.push(json!({"title": title, "url": url, "published": iso_date(&field_of(body, "pubDate"), None, 0), "source": if publisher.is_empty() { "Google News".to_string() } else { publisher }}));
        if out.len() >= 40 {
            break;
        }
    }
    out
}

fn symbol_url(query: &str, lang: &str) -> String {
    format!("https://news.google.com/rss/search?q={}{}", encode_uri_component(query), if lang == "en" { "&hl=en-US&gl=US&ceid=US:en" } else { "&hl=ko&gl=KR&ceid=KR:ko" })
}

/// download one feed: charset from the content-type, else the xml declaration, else utf-8 (TextDecoder semantics)
async fn fetch_text(url: &str, ctx: &Ctx) -> Result<String, String> {
    let r = fetch(crate::http::Request::get(url).timeout(10000)).await?;
    if !r.ok() {
        return Err(format!("{}{}", ctx.m("ui.59165e8bb1ef"), r.status));
    }
    let label = |hay: &str, key: &str, quote: bool| -> Option<String> {
        let p = hay.to_ascii_lowercase().find(key)? + key.len();
        let rest = &hay[p..];
        let rest = if quote { rest.strip_prefix(['"', '\''])? } else { rest };
        let w: String = rest.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-').collect();
        (!w.is_empty()).then_some(w)
    };
    let head: String = r.body.iter().take(200).map(|b| *b as char).collect();
    let cs = r.header("content-type").and_then(|c| label(c, "charset=", false)).or_else(|| label(&head, "encoding=", true)).unwrap_or_else(|| "utf-8".into());
    let enc = encoding_rs::Encoding::for_label(cs.as_bytes()).unwrap_or(encoding_rs::UTF_8);
    Ok(enc.decode_with_bom_removal(&r.body).0.into_owned())
}

pub struct News {
    dir: PathBuf,
    jobs: Jobs,
    memory: Mutex<HashMap<String, Value>>,
    symbols: Mutex<VecDeque<(String, Value)>>,
    slots: tokio::sync::Semaphore,
}

impl News {
    pub fn new(root: &std::path::Path) -> Self {
        News { dir: root.join("news-cache"), jobs: Jobs::default(), memory: Mutex::new(HashMap::new()), symbols: Mutex::new(VecDeque::new()), slots: tokio::sync::Semaphore::new(4) }
    }
    pub async fn idle(&self) {
        self.jobs.idle(None).await
    }
    fn file(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }
    fn saved(&self, id: &str) -> Option<Value> {
        if let Some(v) = self.memory.lock().unwrap().get(id) {
            return Some(v.clone());
        }
        let v: Value = serde_json::from_slice(&std::fs::read(self.file(id)).ok()?).ok()?;
        self.memory.lock().unwrap().insert(id.to_string(), v.clone());
        Some(v)
    }
    fn persist(&self, id: &str, v: &Value) {
        let _ = std::fs::create_dir_all(&self.dir).and_then(|_| write_replace(&self.file(id), jsjson::stringify(v).as_bytes()));
    }

    async fn by_source(&self, ctx: &Ctx, id: &str, force: bool) -> Result<Value, String> {
        let Some(source) = by_id(id) else { return Err(ctx.m("ui.5156077fb811")) };
        let old = self.saved(id);
        let age = old.as_ref().map_or(f64::INFINITY, |o| now_ms() as f64 - js_to_number(g(o, "fetchedAt")));
        if let Some(o) = &old {
            if age < FORCE_MS || (!force && age < FRESH_MS) {
                return Ok(o.clone());
            }
        }
        let job = async {
            let _slot = self.slots.acquire().await.unwrap();
            let attempt: Result<Value, String> = async {
                let xml = fetch_text(source.url, ctx).await?;
                let parsed = parse_source(&xml, source, ctx);
                if parsed.is_empty() {
                    return Err(ctx.m("ui.f73bd1f0d0ee"));
                }
                let value = json!({"source": ctx.name(source), "sourceId": id, "items": parsed, "fetchedAt": now_ms()});
                self.memory.lock().unwrap().insert(id.to_string(), value.clone());
                self.persist(id, &value);
                Ok(value)
            }
            .await;
            match attempt {
                Ok(v) => Ok(v),
                Err(e) => match &old {
                    Some(o) => Ok(spread(Some(o), vec![("stale", Some(Value::Bool(true))), ("error", Some(sv(&e)))])),
                    None => Err(e),
                },
            }
        };
        self.jobs.run(id, job).await
    }

    async fn by_symbol(&self, ctx: &Ctx, params: &Value) -> Result<Value, String> {
        let q = js_trim(&str_or_empty(g(params, "query")).chars().map(|c| if c <= '\u{1f}' || c == '"' { ' ' } else { c }).collect::<String>()).to_string();
        let q = slice_utf16(&q, 80);
        if q.is_empty() {
            return Err(ctx.m("ui.5156077fb811"));
        }
        let lang = if g(params, "lang").and_then(|l| l.as_str()) == Some("en") { "en" } else { "ko" };
        let force = truthy(g(params, "force"));
        let key = format!("{lang}|{q}");
        let old = self.symbols.lock().unwrap().iter().find(|(k, _)| *k == key).map(|(_, v)| v.clone());
        if let Some(o) = &old {
            if !force && (now_ms() as f64 - js_to_number(g(o, "fetchedAt"))) < FRESH_MS {
                return Ok(o.clone());
            }
        }
        let job_key = format!("SYM|{key}");
        let job = async {
            let _slot = self.slots.acquire().await.unwrap();
            let attempt: Result<Value, String> = async {
                let xml = fetch_text(&symbol_url(&format!("\"{q}\" when:7d"), lang), ctx).await?;
                let value = json!({"market": "SYM", "query": q, "items": parse_symbol(&xml, ctx.off), "fetchedAt": now_ms(), "source": "Google News"});
                let mut syms = self.symbols.lock().unwrap();
                syms.retain(|(k, _)| *k != key);
                syms.push_back((key.clone(), value.clone()));
                while syms.len() > 30 {
                    syms.pop_front();
                }
                Ok(value)
            }
            .await;
            match attempt {
                Ok(v) => Ok(v),
                Err(e) => match &old {
                    Some(o) => Ok(spread(Some(o), vec![("stale", Some(Value::Bool(true))), ("error", Some(sv(&e)))])),
                    None => Err(e),
                },
            }
        };
        self.jobs.run(&job_key, job).await
    }

    /// params: {market, source, force, query, lang, list}
    pub async fn get(&self, ctx: &Ctx, params: &Value) -> Result<Value, String> {
        if truthy(g(params, "list")) {
            let list: Vec<Value> = SOURCES.iter().map(|s| json!({"id": s.id, "name": ctx.name(s), "home": s.home, "on": s.on, "urgent": s.urgent})).collect();
            return Ok(json!({ "sources": list }));
        }
        let market = g(params, "market");
        if market.and_then(|m| m.as_str()) == Some("SYM") {
            return self.by_symbol(ctx, params).await;
        }
        let source = g(params, "source");
        let id: Option<String> = if truthy(source) {
            Some(source.and_then(|s| s.as_str()).map(String::from).unwrap_or_else(|| "\u{0}".into()))
        } else {
            let mk = if truthy(market) { market.and_then(|m| m.as_str()).unwrap_or("\u{0}") } else { "US" };
            legacy(mk).map(String::from)
        };
        let Some(id) = id else { return Err(ctx.m("ui.5156077fb811")) };
        let v = self.by_source(ctx, &id, truthy(g(params, "force"))).await?;
        Ok(if truthy(market) { spread(Some(&v), vec![("market", market.cloned())]) } else { v })
    }
}
