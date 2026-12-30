//! Port of `social-feed.cjs` (소셜 sub-tab): follows X and Threads accounts / X lists and returns their latest posts.
//! Channels `social:status`, `social:login`, `social:logout`, `social:fetch`, `social:open`, `social:parse`,
//! `social:image`, `social:translate` (all `{ok,data}` / `{ok:false,error:{message}}`, argument `args||{}`).
//! Same target parsing (`parseTargets`), same page scripts (generated verbatim from the JS, including its `L10N(...)`
//! calls that throw in the page and read as "pending"), same timing (2.5-4 s gap per platform, 24 polls 900/600 ms,
//! scroll and merge), same image cache (160, LRU) and translation cache (300) and Google endpoint / fallback client.
//!
//! Host parts (Tauri / WebView2): a hidden worker window per platform and the login window use their own WebView2 data
//! folder `<userData>/Partitions/penny-social-<x|threads>` (Electron's `persist:` partition; old Electron sessions are
//! not carried over, the viewer signs in once more). Cookies come from that webview (`cookies_for_url`), the image fetch
//! sends them as a Cookie header (reqwest via penny_core::http). Page scripts run through `ICoreWebView2::ExecuteScript`.
//! Differences: no user-agent override (WebView2's own UA already matches its client hints, which is what the JS
//! fixed by hand); `loadURL` = navigate + wait for `document.readyState=='complete'` (30 s); the login window closes
//! itself 1.2 s after the session cookie appears (polled every second instead of `cookies.on('changed')`); SSO
//! pop-ups use WebView2's default pop-up in the same data folder. Network error texts are reqwest's.
//! Contract-test mode (`PENNY_S10_TEST=1`, headless): fake cookies / worker pages from `__test:social:set`, identical
//! to the fakes in rust-host/tests/contract-s10-agents2.cjs; HTTP through PENNY_HTTP_REPLAY fixtures.
use super::agents2_common::*;
use super::main_locale::t as l10n;
use crate::ipc::{Ctx, Router};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

struct Plat {
    partition: &'static str,
    login: &'static str,
    cookie: &'static str,
    hosts: &'static str,
    handle: &'static str,
}
fn plat(p: &str) -> Option<&'static Plat> {
    static X: Plat = Plat {
        partition: "penny-social-x",
        login: "https://x.com/i/flow/login",
        cookie: "auth_token",
        hosts: r"(?i)(^|\.)(x\.com|twitter\.com|twimg\.com)$",
        handle: r"^[A-Za-z0-9_]{1,15}$",
    };
    static T: Plat = Plat {
        partition: "penny-social-threads",
        login: "https://www.threads.com/login",
        cookie: "sessionid",
        hosts: r"(?i)(^|\.)(threads\.com|threads\.net|instagram\.com|cdninstagram\.com|fbcdn\.net)$",
        handle: r"^[A-Za-z0-9_.]{1,30}$",
    };
    match p {
        "x" => Some(&X),
        "threads" => Some(&T),
        _ => None,
    }
}
const OPEN_HOSTS: &str = r"(?i)(^|\.)(x\.com|twitter\.com|t\.co|threads\.com|threads\.net)$";
const IMG_HOSTS: &str = r"(?i)(^|\.)(twimg\.com|cdninstagram\.com|fbcdn\.net)$";
const SSO: &str = r"(?i)(^|\.)(google\.com|gstatic\.com|apple\.com|instagram\.com|facebook\.com)$";
const RESERVED_X: [&str; 15] = ["i", "home", "search", "explore", "settings", "messages", "notifications", "compose", "hashtag", "intent", "share", "login", "signup", "tos", "privacy"];
const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0.0.0 Safari/537.36";

fn tr(key: &str) -> String {
    l10n(&format!("en103.main.social.{key}"), &[])
}
fn tr1(key: &str, k: &str, v: String) -> String {
    l10n(&format!("en103.main.social.{key}"), &[(k, v)])
}
fn platform_name(p: &str) -> String {
    if p == "x" {
        "X".into()
    } else {
        tr("threads")
    }
}

// ------------------------------------------------------------------ targets

#[derive(Clone, Debug, PartialEq)]
pub enum Target {
    User { platform: String, handle: String },
    List { id: String },
}
impl Target {
    pub fn key(&self) -> String {
        match self {
            Target::User { platform, handle } => format!("{platform}:{handle}"),
            Target::List { id } => format!("x:list:{id}"),
        }
    }
    pub fn platform(&self) -> &str {
        match self {
            Target::User { platform, .. } => platform,
            Target::List { .. } => "x",
        }
    }
    pub fn to_value(&self) -> Value {
        match self {
            Target::User { platform, handle } => json!({"platform": platform, "kind": "user", "handle": handle}),
            Target::List { id } => json!({"platform": "x", "kind": "list", "id": id}),
        }
    }
}
/// `check(platform, handle)`
fn check(platform: &str, handle: &str) -> Result<Target, String> {
    let p = plat(platform).ok_or_else(|| tr("onlyXThreads"))?;
    if !test(p.handle, handle) {
        let shown = if platform == "x" { "X".to_string() } else { tr("threads") };
        return Err(l10n("en103.main.social.badHandle", &[("platform", shown), ("handle", handle.to_string())]));
    }
    Ok(Target::User { platform: platform.into(), handle: handle.to_lowercase() })
}
enum FromUrl {
    T(Target),
    Foreign(String),
    None,
}
/// `fromUrl(raw)`
fn from_url(raw: &str) -> Result<FromUrl, String> {
    let s = if test(r"(?i)^[a-z]+://", raw) { raw.to_string() } else { format!("https://{raw}") };
    let Ok(u) = url::Url::parse(&s) else { return Ok(FromUrl::None) };
    let host0 = u.host_str().unwrap_or("").to_string();
    let host = re(r"^(www\.|mobile\.|m\.)").replace(&host0, "").to_lowercase();
    let seg: Vec<String> = u.path().split('/').filter(|x| !x.is_empty()).map(String::from).collect();
    let s0 = seg.first().cloned();
    let num = |i: usize| test(r"^\d+$", seg.get(i).map(String::as_str).unwrap_or(""));
    if host == "x.com" || host == "twitter.com" {
        if s0.as_deref().map(str::to_lowercase).as_deref() == Some("i") && seg.get(1).map(String::as_str) == Some("lists") && num(2) {
            return Ok(FromUrl::T(Target::List { id: seg[2].clone() }));
        }
        if seg.get(1).map(String::as_str) == Some("lists") && num(2) {
            return Ok(FromUrl::T(Target::List { id: seg[2].clone() }));
        }
        if s0.as_deref().map(str::to_lowercase).as_deref() == Some("i") && seg.get(1).map(String::as_str) == Some("web") && seg.get(2).map(String::as_str) == Some("status") {
            return Err(tr("noAuthor"));
        }
        let Some(s0) = s0.filter(|s| !RESERVED_X.contains(&s.to_lowercase().as_str())) else { return Err(tr("notXUrl")) };
        return check("x", &s0).map(FromUrl::T);
    }
    if host == "threads.com" || host == "threads.net" {
        let Some(h) = s0.as_deref().and_then(|s| s.strip_prefix('@')) else { return Err(tr("notThreadsUrl")) };
        return check("threads", h).map(FromUrl::T);
    }
    if host == "t.co" {
        return Err(tr("tco"));
    }
    Ok(FromUrl::Foreign(host))
}
/// `parseTargets(input)`
pub fn parse_targets(input: Option<&Value>) -> Result<Vec<Target>, String> {
    let raw = if truthy(input) { tpl(input) } else { String::new() };
    let raw = trim(&raw).to_string();
    if raw.is_empty() {
        return Err(tr("enterAccount"));
    }
    let mut out: Vec<Target> = vec![];
    let add = |out: &mut Vec<Target>, t: Target| {
        if !out.iter().any(|o| o.key() == t.key()) {
            out.push(t);
        }
    };
    let mut foreign = String::new();
    let urlish = re(r"(?i)(?:https?://)?(?:www\.|mobile\.|m\.)?(?:x\.com|twitter\.com|threads\.com|threads\.net|t\.co)/[^\s,]*|https?://[^\s,]+");
    let urls: Vec<String> = urlish.find_iter(&raw).map(|m| m.as_str().to_string()).collect();
    for u in &urls {
        match from_url(u)? {
            FromUrl::Foreign(h) => foreign = h,
            FromUrl::T(t) => add(&mut out, t),
            FromUrl::None => {}
        }
    }
    let mut rest = raw.clone();
    for u in &urls {
        rest = rest.replacen(u.as_str(), " ", 1);
    }
    let at = re(r"(?i)(?:^|[\s,(（:：])(?:(threads|스레드)\s*[:：]?\s*)?@([A-Za-z0-9_.]{1,30})");
    for m in at.captures_iter(&rest) {
        let platform = if m.get(1).is_some_and(|x| !x.as_str().is_empty()) { "threads" } else { "x" };
        let h = re(r"\.+$").replace(&m[2], "").to_string();
        match check(platform, &h) {
            Ok(t) => add(&mut out, t),
            Err(e) => {
                if out.is_empty() && urls.is_empty() {
                    return Err(e);
                }
            }
        }
    }
    for m in re(r"(?i)(?:list|lists|리스트)\s*[:：#]?\s*(\d{5,25})").captures_iter(&rest) {
        add(&mut out, Target::List { id: m[1].to_string() });
    }
    if out.is_empty() {
        let w = trim(&rest).to_string();
        if test(r"^[A-Za-z0-9_]{1,15}$", &w) {
            add(&mut out, check("x", &w)?);
        }
    }
    if out.is_empty() {
        return Err(if foreign.is_empty() { tr("enterOne") } else { tr1("foreign", "foreign", foreign) });
    }
    Ok(out)
}
/// `parseTarget(input)`
pub fn parse_target(input: Option<&Value>) -> Result<Target, String> {
    if let Some(v) = input.filter(|v| truthy(Some(v)) && (v.is_object() || v.is_array())) {
        let tv = Some(v);
        if get(tv, "kind").and_then(Value::as_str) == Some("list") {
            let id = tpl(get(tv, "id"));
            if tpl(get(tv, "platform")) != "x" || !test(r"^\d{1,25}$", &id) {
                return Err(tr("badListId"));
            }
            return Ok(Target::List { id });
        }
        let h = if truthy(get(tv, "handle")) { tpl(get(tv, "handle")) } else { String::new() };
        return check(&tpl(get(tv, "platform")), &h);
    }
    Ok(parse_targets(input)?.remove(0))
}

/// `encodeURIComponent(s)`
pub fn encode_uri_component(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

// ------------------------------------------------------------------ service

struct Login {
    closed: tokio::sync::watch::Receiver<bool>,
}
pub struct Service {
    ctx: Arc<Ctx>,
    test: bool,
    queue: HashMap<&'static str, tokio::sync::Mutex<()>>,
    last: Mutex<HashMap<String, f64>>,
    logins: Mutex<HashMap<String, Login>>,
    images: Mutex<VecDeque<(String, String)>>,
    trs: Mutex<VecDeque<(String, Value)>>,
}
static SVC: OnceLock<Arc<Service>> = OnceLock::new();

fn weight(x: &Value) -> usize {
    let xv = Some(x);
    get(xv, "images").and_then(Value::as_array).map(|a| a.len()).unwrap_or(0)
        + truthy(get(xv, "video")) as usize
        + truthy(get(xv, "quote")) as usize
        + truthy(get(xv, "card")) as usize
        + truthy(get(xv, "text")) as usize
}
fn tidy(v: Option<&Value>) -> String {
    let s = if truthy(v) { tpl(v) } else { String::new() };
    re(r" ?\n(@[A-Za-z0-9_.]+)\n ?").replace_all(&s, " ${1} ").to_string()
}
fn script_for(t: &Target) -> String {
    match t {
        Target::List { .. } => SCRIPT_X.replacen("\"__want__\"", "null", 1),
        Target::User { platform, handle } if platform == "x" => SCRIPT_X.replacen("\"__want__\"", &stringify(&json!(handle.to_lowercase()), None), 1),
        Target::User { handle, .. } => SCRIPT_THREADS.replacen("\"__want__\"", &stringify(&json!(handle), None), 1),
    }
}
fn page_url(t: &Target) -> String {
    match t {
        Target::List { id } => format!("https://x.com/i/lists/{id}"),
        Target::User { platform, handle } if platform == "x" => format!("https://x.com/{handle}"),
        Target::User { handle, .. } => format!("https://www.threads.com/@{handle}"),
    }
}
async fn sleep(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await
}

impl Service {
    fn new(ctx: &Arc<Ctx>) -> Service {
        let mut queue = HashMap::new();
        queue.insert("x", tokio::sync::Mutex::new(()));
        queue.insert("threads", tokio::sync::Mutex::new(()));
        Service {
            ctx: ctx.clone(),
            test: test_mode(ctx),
            queue,
            last: Mutex::new(HashMap::new()),
            logins: Mutex::new(HashMap::new()),
            images: Mutex::new(VecDeque::new()),
            trs: Mutex::new(VecDeque::new()),
        }
    }
    fn pick(platform: Option<&Value>) -> Result<(&'static str, &'static Plat), String> {
        let p = tpl(platform);
        match p.as_str() {
            "x" => Ok(("x", plat("x").unwrap())),
            "threads" => Ok(("threads", plat("threads").unwrap())),
            _ => Err(tr("onlyXThreads")),
        }
    }
    /// `status()` -> {x: bool, threads: bool}
    pub async fn status(&self) -> Value {
        let mut out = Map::new();
        for k in ["x", "threads"] {
            out.insert(k.into(), json!(self.signed_in(k).await));
        }
        Value::Object(out)
    }
    async fn signed_in(&self, platform: &str) -> bool {
        let p = plat(platform).unwrap();
        if self.test {
            return truthy(tstate().lock().unwrap().get("cookies").and_then(|c| c.get(platform)));
        }
        let Ok(w) = host::worker(&self.ctx, platform) else { return false };
        host::cookies(&w).await.iter().any(|(n, v)| n == p.cookie && !v.is_empty())
    }
    async fn login(&self, a: &Value) -> Result<Value, String> {
        let (platform, p) = Self::pick(get(Some(a), "platform"))?;
        if self.test {
            return Err("no window (test)".into());
        }
        let rx = {
            let existing = self.logins.lock().unwrap().get(platform).map(|l| l.closed.clone());
            match existing.filter(|rx| !*rx.borrow()) {
                Some(rx) => {
                    host::focus_login(&self.ctx, platform);
                    rx
                }
                None => {
                    let title = tr1("loginTitle", "platform", platform_name(platform));
                    let rx = host::open_login(&self.ctx, platform, p, &title)?;
                    self.logins.lock().unwrap().insert(platform.into(), Login { closed: rx.clone() });
                    rx
                }
            }
        };
        let mut rx = rx;
        let _ = rx.wait_for(|v| *v).await;
        self.logins.lock().unwrap().remove(platform);
        Ok(self.status().await)
    }
    async fn logout(&self, a: &Value) -> Result<Value, String> {
        let (platform, _) = Self::pick(get(Some(a), "platform"))?;
        if self.test {
            test_log(json!({"op": "logout", "platform": platform}));
            if let Some(Value::Object(c)) = tstate().lock().unwrap().get_mut("cookies") {
                c.remove(platform);
            }
            return Ok(self.status().await);
        }
        let w = host::worker(&self.ctx, platform)?;
        host::clear(&w).await;
        let st = self.status().await;
        let _ = w.destroy();
        Ok(st)
    }
    async fn load(&self, platform: &str, url: &str) -> Result<(), String> {
        if self.test {
            test_log(json!({"op": "load", "url": url}));
            let f = tstate().lock().unwrap().get("loadFail").and_then(|m| m.get(url)).cloned();
            return match f {
                Some(e) => Err(tpl(Some(&e))),
                None => Ok(()),
            };
        }
        let w = host::worker(&self.ctx, platform)?;
        host::load(&w, url).await
    }
    async fn exec(&self, platform: &str, url: &str, code: &str) -> Result<Value, String> {
        if self.test {
            test_log(json!({"op": "exec", "code": code}));
            if code.starts_with("window.scrollBy") {
                return Ok(Value::Null);
            }
            let mut t = tstate().lock().unwrap();
            let pos = {
                let c = t.entry("pagePos").or_insert(json!({}));
                let n = c.get(url).and_then(Value::as_u64).unwrap_or(0);
                c[url] = json!(n + 1);
                n as usize
            };
            let list = t.get("pages").and_then(|p| p.get(url)).and_then(Value::as_array).cloned().unwrap_or_default();
            let e = list.get(pos).or(list.last()).cloned().unwrap_or(json!({"value": {"pending": true}}));
            return match e.get("throw") {
                Some(x) => Err(tpl(Some(x))),
                None => Ok(e.get("value").cloned().unwrap_or(Value::Null)),
            };
        }
        let w = host::worker(&self.ctx, platform)?;
        host::exec(&w, code).await
    }
    async fn fetch_one(&self, t: &Target) -> Result<Value, String> {
        let platform = t.platform().to_string();
        let list = matches!(t, Target::List { .. });
        let gap = 2500.0 + random() * 1500.0 - (clock() - self.last.lock().unwrap().get(&platform).copied().unwrap_or(0.0));
        if gap > 0.0 {
            sleep(gap as u64).await;
        }
        self.last.lock().unwrap().insert(platform.clone(), clock());
        let url = page_url(t);
        if let Err(e) = self.load(&platform, &url).await {
            if !test("ERR_ABORTED", &e) {
                return Err(tr1("openFail", "reason", e));
            }
        }
        let script = script_for(t);
        let pending = |v: &Value| !v.is_object() || truthy(v.get("pending"));
        let mut r = json!({"pending": true});
        let mut i = 0;
        while i < 24 && pending(&r) {
            sleep(if i > 0 { 600 } else { 900 }).await;
            r = self.exec(&platform, &url, &script).await.unwrap_or(json!({"pending": true}));
            if !pending(&r) && !truthy(r.get("error")) && r.get("posts").and_then(Value::as_array).map(|a| a.len()).unwrap_or(0) < 3 && i < 6 {
                r = json!({"pending": true, "keep": r});
            }
            i += 1;
        }
        if pending(&r) && truthy(r.get("keep")) {
            r = r["keep"].clone();
        }
        if pending(&r) {
            let logged = self.signed_in(&platform).await;
            return Ok(if logged {
                json!({"ok": false, "code": "empty", "error": tr("postNotFound")})
            } else {
                json!({"ok": false, "code": "login", "error": tr1("needLogin", "platform", platform_name(&platform))})
            });
        }
        if truthy(r.get("error")) {
            return Ok(json!({"ok": false, "code": r.get("code").cloned().unwrap_or(Value::Null), "error": r["error"].clone()}));
        }
        let mut all: Vec<(String, Value)> = vec![];
        let merge = |all: &mut Vec<(String, Value)>, list: Option<&Value>| {
            for x in list.and_then(Value::as_array).cloned().unwrap_or_default() {
                let id = tpl(x.get("id"));
                match all.iter().position(|(k, _)| *k == id) {
                    None => all.push((id, x)),
                    Some(i) => {
                        if weight(&x) > weight(&all[i].1) {
                            all[i].1 = x;
                        }
                    }
                }
            }
        };
        merge(&mut all, r.get("posts"));
        sleep(500).await;
        merge(&mut all, self.exec(&platform, &url, &script).await.ok().as_ref().and_then(|v| v.get("posts")));
        let (rounds, enough) = if list { (3, 20) } else { (2, 12) };
        let mut k = 0;
        while k < rounds && all.len() < enough {
            let _ = self.exec(&platform, &url, "window.scrollBy(0,2000)").await;
            sleep(1400).await;
            merge(&mut all, self.exec(&platform, &url, &script).await.ok().as_ref().and_then(|v| v.get("posts")));
            k += 1;
        }
        let posts: Vec<Value> = all
            .into_iter()
            .map(|(_, x)| {
                let mut m = x.as_object().cloned().unwrap_or_default();
                let video = m.get("video").cloned();
                m.insert("text".into(), json!(tidy(x.get("text"))));
                m.insert("video".into(), if video.as_ref().and_then(Value::as_str) == Some("poster") { json!("") } else { video.clone().unwrap_or_else(crate::ipc::undef) });
                m.insert("hasVideo".into(), json!(truthy(video.as_ref())));
                let quote = match x.get("quote") {
                    Some(q) if truthy(Some(q)) => {
                        let mut qm = q.as_object().cloned().unwrap_or_default();
                        let qv = qm.get("video").cloned();
                        qm.insert("text".into(), json!(tidy(q.get("text"))));
                        qm.insert("video".into(), if qv.as_ref().and_then(Value::as_str) == Some("poster") { json!("") } else { qv.clone().unwrap_or_else(crate::ipc::undef) });
                        qm.insert("hasVideo".into(), json!(truthy(qv.as_ref())));
                        Value::Object(qm)
                    }
                    _ => Value::Null,
                };
                m.insert("quote".into(), quote);
                Value::Object(m)
            })
            .collect();
        let mut out = Map::new();
        out.insert("ok".into(), json!(true));
        if let Value::Object(tm) = t.to_value() {
            out.extend(tm);
        }
        out.insert("name".into(), if truthy(r.get("name")) { r["name"].clone() } else { json!("") });
        out.insert("avatar".into(), if truthy(r.get("avatar")) { r["avatar"].clone() } else { json!("") });
        out.insert("posts".into(), Value::Array(posts));
        out.insert("at".into(), jnum(clock()));
        Ok(Value::Object(out))
    }
    async fn fetch(&self, a: &Value) -> Result<Value, String> {
        let t = parse_target(get(Some(a), "target"))?;
        let q = self.queue.get(if t.platform() == "x" { "x" } else { "threads" }).unwrap();
        let _g = q.lock().await;
        self.fetch_one(&t).await
    }
    fn url_of(a: &Value) -> Result<url::Url, String> {
        let s = tpl(get(Some(a), "url"));
        url::Url::parse(&s).map_err(|_| "Invalid URL".to_string())
    }
    async fn image(&self, a: &Value) -> Result<Value, String> {
        let u = Self::url_of(a)?;
        let host = u.host_str().unwrap_or("").to_string();
        if u.scheme() != "https" || !test(IMG_HOSTS, &host) {
            return Err(tr("imgOnly"));
        }
        let href = u.as_str().to_string();
        {
            let mut im = self.images.lock().unwrap();
            if let Some(i) = im.iter().position(|(k, _)| *k == href) {
                let e = im.remove(i).unwrap();
                let v = e.1.clone();
                im.push_back(e);
                return Ok(json!(v));
            }
        }
        let platform = if test(r"(?i)twimg\.com$", &host) { "x" } else { "threads" };
        let mut req = penny_core::http::Request::get(href.clone()).header("User-Agent", UA);
        if !self.test {
            if let Ok(w) = host::worker(&self.ctx, platform) {
                let cookie = host::cookies_for(&w, &u).await.iter().map(|(n, v)| format!("{n}={v}")).collect::<Vec<_>>().join("; ");
                if !cookie.is_empty() {
                    req = req.header("Cookie", cookie);
                }
            }
        }
        let r = penny_core::http::send(req).await.map_err(|e| e.to_string())?;
        if !r.ok() {
            return Err(tr1("imgFail", "status", r.status.to_string()));
        }
        let ct = r.header("content-type").unwrap_or("image/jpeg").to_string();
        let ty = ct.split(';').next().unwrap_or("").to_string();
        let ty = if ct.is_empty() { "image/jpeg".to_string() } else { ty };
        if !ty.starts_with("image/") {
            return Err(tr("notImg"));
        }
        if r.body.len() as f64 > 4e6 {
            return Err(tr("imgBig"));
        }
        use base64::Engine as _;
        let v = format!("data:{ty};base64,{}", base64::engine::general_purpose::STANDARD.encode(&r.body));
        let mut im = self.images.lock().unwrap();
        if let Some(i) = im.iter().position(|(k, _)| *k == href) {
            im.remove(i);
        }
        im.push_back((href, v.clone()));
        while im.len() > 160 {
            im.pop_front();
        }
        Ok(json!(v))
    }
    async fn open(&self, a: &Value) -> Result<Value, String> {
        let u = Self::url_of(a)?;
        if u.scheme() != "https" {
            return Err(tr("httpsOnly"));
        }
        if truthy(get(Some(a), "post")) && !test(OPEN_HOSTS, u.host_str().unwrap_or("")) {
            return Err(tr("postsOnly"));
        }
        if self.test {
            test_log(json!({"op": "openExternal", "url": u.as_str()}));
        }
        super::market_common::open_external(&self.ctx, u.as_str())?;
        Ok(json!({"opened": true}))
    }
    async fn translate(&self, a: &Value) -> Result<Value, String> {
        let av = Some(a);
        let text = if truthy(get(av, "text")) { tpl(get(av, "text")) } else { String::new() };
        let s = crate::jsutil::slice16(&text, 4500);
        if trim(&s).is_empty() {
            return Err(tr("trEmpty"));
        }
        let to = match get(av, "to") {
            None => "ko".to_string(),
            v => tpl(v),
        };
        if !test(r"^(ko|en|ja|zh-CN|zh-TW)$", &to) {
            return Err(tr("trLang"));
        }
        let key = format!("{to}\n{s}");
        if let Some((_, v)) = self.trs.lock().unwrap().iter().find(|(k, _)| *k == key) {
            return Ok(v.clone());
        }
        let ask = |client: &str| {
            let url = format!("https://translate.googleapis.com/translate_a/single?client={client}&sl=auto&tl={to}&dt=t");
            let body = format!("q={}", encode_uri_component(&s));
            penny_core::http::send(
                penny_core::http::Request::post(url, body.into_bytes())
                    .header("Content-Type", "application/x-www-form-urlencoded;charset=UTF-8")
                    .header("User-Agent", UA)
                    .timeout(15000),
            )
        };
        let fail = |status: String| tr1("trFail", "status", status);
        let mut r = ask("gtx").await.map_err(|e| fail(err_status(&format!("{e:#}"))))?;
        if r.status == 429 || r.status == 403 {
            r = ask("dict-chrome-ex").await.map_err(|e| fail(err_status(&format!("{e:#}"))))?;
        }
        if !r.ok() {
            return Err(fail(r.status.to_string()));
        }
        let j: Option<Value> = serde_json::from_slice(&r.body).ok();
        let jv = j.as_ref();
        let text: String = jv
            .and_then(|j| j.get(0))
            .and_then(Value::as_array)
            .map(|a| a.iter().map(|x| x.get(0).and_then(Value::as_str).unwrap_or("").to_string()).collect())
            .unwrap_or_default();
        let from = jv.and_then(|j| j.get(2)).and_then(Value::as_str).unwrap_or("").to_string();
        if text.is_empty() {
            return Err(fail("empty".into()));
        }
        let out = json!({"text": text, "from": from});
        let mut trs = self.trs.lock().unwrap();
        trs.push_back((key, out.clone()));
        while trs.len() > 300 {
            trs.pop_front();
        }
        Ok(out)
    }
}
/// `e.name==='TimeoutError'?'timeout':(e.code||e.message)` for a reqwest error text
fn err_status(msg: &str) -> String {
    if msg.to_lowercase().contains("timed out") || msg.to_lowercase().contains("timeout") {
        "timeout".into()
    } else {
        msg.to_string()
    }
}

/// `dispose()` (before-quit): close the hidden workers.
pub fn dispose(ctx: &Ctx) {
    for p in ["x", "threads"] {
        if let Some(w) = host::find(ctx, &format!("social-{p}-worker")) {
            let _ = w.destroy();
        }
    }
}

// ------------------------------------------------------------------ host windows (Tauri / WebView2)

mod host {
    use super::*;
    use tauri::{Manager as _, WebviewUrl, WebviewWindowBuilder};

    pub fn find(ctx: &Ctx, label: &str) -> Option<tauri::WebviewWindow> {
        ctx.app.as_ref()?.get_webview_window(label)
    }
    fn data_dir(ctx: &Ctx, p: &Plat) -> std::path::PathBuf {
        ctx.user_data.join("Partitions").join(p.partition)
    }
    fn host_ok(p: &'static Plat, u: &url::Url) -> bool {
        test(p.hosts, u.host_str().unwrap_or(""))
    }
    /// `worker(platform)`: hidden 1100x1600 window, navigation only to the platform's hosts, no pop-ups, muted.
    pub fn worker(ctx: &Ctx, platform: &str) -> Result<tauri::WebviewWindow, String> {
        let label = format!("social-{platform}-worker");
        if let Some(w) = find(ctx, &label) {
            return Ok(w);
        }
        let app = ctx.app.as_ref().ok_or("no app")?;
        let p = plat(platform).ok_or("platform")?;
        let w = WebviewWindowBuilder::new(app, &label, WebviewUrl::External(url::Url::parse("about:blank").unwrap()))
            .visible(false)
            .inner_size(1100.0, 1600.0)
            .data_directory(data_dir(ctx, p))
            .on_navigation(move |u| u.scheme() == "about" || host_ok(p, u))
            .on_new_window(|_, _| tauri::webview::NewWindowResponse::Deny)
            .build()
            .map_err(|e| e.to_string())?;
        mute(&w);
        // `window.close()` in the page: wry would drop only the webview and leave a dead hidden window that `find` keeps
        // returning; destroy it instead, so the next call builds a fresh worker (Electron: 'closed' -> delete workers[p])
        crate::wins::close_with_page(&w);
        Ok(w)
    }
    #[cfg(windows)]
    fn mute(w: &tauri::WebviewWindow) {
        let _ = w.with_webview(|pw| unsafe {
            use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2_8;
            use windows62::core::Interface as _;
            if let Ok(wv) = pw.controller().CoreWebView2() {
                if let Ok(w8) = wv.cast::<ICoreWebView2_8>() {
                    let _ = w8.SetIsMuted(true);
                }
            }
        });
    }
    #[cfg(not(windows))]
    fn mute(_w: &tauri::WebviewWindow) {}

    pub async fn cookies(w: &tauri::WebviewWindow) -> Vec<(String, String)> {
        let w = w.clone();
        tokio::task::spawn_blocking(move || w.cookies().map(|v| v.into_iter().map(|c| (c.name().to_string(), c.value().to_string())).collect()).unwrap_or_default())
            .await
            .unwrap_or_default()
    }
    pub async fn cookies_for(w: &tauri::WebviewWindow, u: &url::Url) -> Vec<(String, String)> {
        let (w, u) = (w.clone(), u.clone());
        tokio::task::spawn_blocking(move || w.cookies_for_url(u).map(|v| v.into_iter().map(|c| (c.name().to_string(), c.value().to_string())).collect()).unwrap_or_default())
            .await
            .unwrap_or_default()
    }
    pub async fn clear(w: &tauri::WebviewWindow) {
        let w = w.clone();
        let _ = tokio::task::spawn_blocking(move || w.clear_all_browsing_data()).await;
    }
    /// `loadURL`: navigate, then wait until the new document is complete (30 s).
    pub async fn load(w: &tauri::WebviewWindow, url: &str) -> Result<(), String> {
        let u = url::Url::parse(url).map_err(|e| e.to_string())?;
        w.navigate(u).map_err(|e| e.to_string())?;
        let start = std::time::Instant::now();
        sleep(300).await;
        while start.elapsed() < Duration::from_secs(30) {
            if let Ok(Value::String(s)) = exec(w, "document.readyState+'|'+location.href").await {
                let (state, href) = s.split_once('|').unwrap_or(("", ""));
                if state == "complete" && href != "about:blank" {
                    return Ok(());
                }
            }
            sleep(250).await;
        }
        Err("ERR_TIMED_OUT".into())
    }
    /// `webContents.executeJavaScript(code, true)` on an external page: `ICoreWebView2::ExecuteScript` (JSON result).
    #[cfg(windows)]
    pub async fn exec(w: &tauri::WebviewWindow, code: &str) -> Result<Value, String> {
        use webview2_com::ExecuteScriptCompletedHandler;
        use windows62::core::{HSTRING, PCWSTR};
        let (tx, rx) = tokio::sync::oneshot::channel::<Result<String, String>>();
        let code = code.to_string();
        w.with_webview(move |pw| unsafe {
            let wv = match pw.controller().CoreWebView2() {
                Ok(w) => w,
                Err(e) => {
                    let _ = tx.send(Err(e.to_string()));
                    return;
                }
            };
            let handler = ExecuteScriptCompletedHandler::create(Box::new(move |hr, json| {
                let _ = tx.send(hr.map(|_| json).map_err(|e| e.to_string()));
                Ok(())
            }));
            let s = HSTRING::from(code.as_str());
            let _ = wv.ExecuteScript(PCWSTR(s.as_ptr()), &handler);
        })
        .map_err(|e| e.to_string())?;
        let text = tokio::time::timeout(Duration::from_secs(60), rx).await.map_err(|_| "executeJavaScript timeout".to_string())?.map_err(|_| "ExecuteScript failed".to_string())??;
        serde_json::from_str(&text).map_err(|e| e.to_string())
    }
    #[cfg(not(windows))]
    pub async fn exec(_w: &tauri::WebviewWindow, _code: &str) -> Result<Value, String> {
        Err("not supported".into())
    }
    pub fn focus_login(ctx: &Ctx, platform: &str) {
        if let Some(w) = find(ctx, &format!("social-{platform}-login")) {
            let _ = w.set_focus();
        }
    }
    /// The login window: visible 520x760, same data folder, only https pages of the platform and its SSO providers;
    /// closes itself 1.2 s after the session cookie appears. The receiver turns true when it is gone.
    pub fn open_login(ctx: &Ctx, platform: &str, p: &'static Plat, title: &str) -> Result<tokio::sync::watch::Receiver<bool>, String> {
        let app = ctx.app.as_ref().ok_or("no app")?;
        let label = format!("social-{platform}-login");
        let ok = move |u: &url::Url| u.scheme() == "https" && (host_ok(p, u) || test(SSO, u.host_str().unwrap_or("")));
        let w = WebviewWindowBuilder::new(app, &label, WebviewUrl::External(url::Url::parse(p.login).map_err(|e| e.to_string())?))
            .title(title)
            .inner_size(520.0, 760.0)
            .data_directory(data_dir(ctx, p))
            .on_navigation(move |u| ok(u))
            .on_new_window(move |u, _| if ok(&u) { tauri::webview::NewWindowResponse::Allow } else { tauri::webview::NewWindowResponse::Deny })
            .build()
            .map_err(|e| e.to_string())?;
        let (tx, rx) = tokio::sync::watch::channel(false);
        let tx = Arc::new(tx);
        let t2 = tx.clone();
        w.on_window_event(move |e| {
            if matches!(e, tauri::WindowEvent::Destroyed) {
                t2.send_replace(true);
            }
        });
        // a page that calls `window.close()` closes the login window (Electron: the BrowserWindow closes, `_done` resolves);
        // without this wry dropped only the webview and an empty window stayed until the viewer closed it
        crate::wins::close_with_page(&w);
        let w2 = w.clone();
        let cookie = p.cookie;
        tokio::spawn(async move {
            loop {
                sleep(1000).await;
                if *tx.borrow() {
                    break;
                }
                if cookies(&w2).await.iter().any(|(n, v)| n == cookie && !v.is_empty()) {
                    sleep(1200).await;
                    let _ = w2.close();
                    break;
                }
            }
        });
        Ok(rx)
    }
}

// ------------------------------------------------------------------ contract-test fakes

fn tstate() -> &'static Mutex<Map<String, Value>> {
    static T: OnceLock<Mutex<Map<String, Value>>> = OnceLock::new();
    T.get_or_init(Default::default)
}
fn test_log(v: Value) {
    let mut t = tstate().lock().unwrap();
    t.entry("log").or_insert(json!([])).as_array_mut().unwrap().push(v);
}

pub fn register(r: &mut Router, ctx: &Arc<Ctx>) {
    let svc = SVC.get_or_init(|| Arc::new(Service::new(ctx))).clone();
    const NAMES: [&str; 8] = ["social:status", "social:login", "social:logout", "social:fetch", "social:open", "social:parse", "social:image", "social:translate"];
    for name in NAMES {
        let svc = svc.clone();
        r.handle(name, move |c| {
            let svc = svc.clone();
            async move {
                let raw = crate::ipc::unwrap(c.args.first().cloned().unwrap_or(Value::Null));
                let a = if truthy(Some(&raw)) { raw } else { json!({}) };
                let r: Result<Value, String> = match name {
                    "social:status" => Ok(svc.status().await),
                    "social:login" => svc.login(&a).await,
                    "social:logout" => svc.logout(&a).await,
                    "social:fetch" => svc.fetch(&a).await,
                    "social:open" => svc.open(&a).await,
                    "social:parse" => parse_targets(get(Some(&a), "input")).map(|v| Value::Array(v.iter().map(Target::to_value).collect())),
                    "social:image" => svc.image(&a).await,
                    _ => svc.translate(&a).await,
                };
                Ok(envelope(r))
            }
        });
    }
    if !test_mode(ctx) {
        return;
    }
    r.handle("__test:social:set", |c| async move {
        let v = crate::ipc::unwrap(c.args.first().cloned().unwrap_or(Value::Null));
        let mut t = tstate().lock().unwrap();
        if let Value::Object(m) = v {
            for (k, x) in m {
                if k == "clock" {
                    set_test_clock(x.get("now").and_then(Value::as_f64), x.get("random").and_then(Value::as_f64));
                    continue;
                }
                t.insert(k, x);
            }
        }
        Ok(Value::Null)
    });
    r.handle("__test:social:log", |_c| async move {
        let mut t = tstate().lock().unwrap();
        Ok(crate::ipc::wrap(t.insert("log".into(), json!([])).unwrap_or(json!([]))))
    });
}

// generated from social-feed.cjs scriptX / scriptThreads (node, 2026-12-09): page scripts with the want handle as JSON
const SCRIPT_X: &str = r#"(()=>{const want="__want__",body=document.body?.innerText||'';
 if(/\/(i\/flow\/)?login/.test(location.pathname))return {error:L10N('en103.main.social.xLogin'),code:'login'};
 if(/Rate limit exceeded/i.test(body))return {error:L10N('en103.main.social.xRate'),code:'rate'};
 if(document.querySelector('iframe[src*="arkose"],iframe[src*="challenge"]'))return {error:L10N('en103.main.social.xCheck'),code:'captcha'};
 if(/This account doesn.t exist|이 계정은 존재하지 않습니다/.test(body))return {error:L10N('en103.main.social.xNoAcc'),code:'missing'};
 if(/Account suspended|계정이 정지/.test(body))return {error:L10N('en103.main.social.xSusp'),code:'missing'};
 if(/These posts are protected|이 게시물은 보호되어/.test(body))return {error:L10N('en103.main.social.xPriv'),code:'private'};
 if(!want&&/This List is (private|unavailable)|이 리스트는 (비공개|사용할 수 없)/i.test(body))return {error:L10N('en103.main.social.xList'),code:'missing'};
 const arts=[...document.querySelectorAll('article[data-testid="tweet"]')].filter(a=>!a.parentElement.closest('article'));
 if(!arts.length)return {pending:true};
 // links come as hidden 'https://' + visible part + hidden rest; join them without the line breaks; emoji are <img alt>
 const textOf=n=>{if(!n)return '';let s='';const walk=e=>{for(const c of e.childNodes){if(c.nodeType===3)s+=c.nodeValue;else if(c.nodeType===1){if(c.tagName==='IMG')s+=c.alt||'';else if(c.tagName==='BR')s+='\n';else if(c.tagName==='A'&&!/^[@#$]/.test(c.textContent.trim()))s+=c.textContent.replace(/\s+/g,'').replace(/…$/,'');else walk(c);}}};walk(n);return s.trim();};
 const who=(root,skip)=>{const un=[...root.querySelectorAll('[data-testid="User-Name"]')].find(n=>!skip||!skip.contains(n));if(!un)return {};const lines=un.innerText.split('\n').map(s=>s.trim()).filter(Boolean);
  return {name:lines[0]||'',author:(lines.find(l=>l.startsWith('@'))||'').slice(1).toLowerCase()};};
 const media=(root,skip)=>{const ok=n=>!skip||!skip.contains(n);
  // each photo box holds an <img> once drawn; before that only its background-image style has the address
  const images=[...root.querySelectorAll('[data-testid="tweetPhoto"]')].filter(b=>ok(b)&&!b.closest('[data-testid="videoPlayer"],[data-testid="videoComponent"]')&&!b.querySelector('[data-testid="videoPlayer"],[data-testid="videoComponent"]'))
   .map(b=>b.querySelector('img')?.src||((b.querySelector('[style*="background-image"]')?.style.backgroundImage||'').match(/url\("?'?([^"')]+)/)||[])[1]||'').filter(Boolean).slice(0,4);
  const vp=[...root.querySelectorAll('[data-testid="videoPlayer"],[data-testid="videoComponent"]')].find(ok);
  const video=vp?(vp.querySelector('video')?.poster||vp.querySelector('img')?.src||'poster'):'';
  return {images,video};};
 const posts=[];for(const a of arts){
  const q=[...a.querySelectorAll('div[role="link"]')].find(d=>d.querySelector('[data-testid="User-Name"]'));
  const link=[...a.querySelectorAll('a[href*="/status/"]')].find(x=>x.querySelector('time')&&!(q&&q.contains(x)));if(!link)continue;
  const url=new URL(link.getAttribute('href'),location.origin).href,id=(url.match(/status\/(\d+)/)||[])[1];if(!id)continue;
  const ctx=a.querySelector('[data-testid="socialContext"]')?.innerText||'',w=who(a,q),author=w.author||(link.getAttribute('href').split('/')[1]||'').toLowerCase();
  const text=textOf([...a.querySelectorAll('[data-testid="tweetText"]')].find(t=>!(q&&q.contains(t))));
  const av=[...a.querySelectorAll('[data-testid="Tweet-User-Avatar"] img')].find(i=>!(q&&q.contains(i)))?.src||'';
  const cw=[...a.querySelectorAll('[data-testid="card.wrapper"]')].find(c=>!(q&&q.contains(c)));
  const card=cw?{url:cw.querySelector('a[href]')?.href||'',image:cw.querySelector('img')?.src||'',title:cw.innerText.split('\n').map(s=>s.trim()).filter(Boolean).slice(0,3).join(' · ').slice(0,200)}:null;
  let quote=null;if(q){const qw=who(q);quote={author:qw.author,name:qw.name,time:q.querySelector('time')?.getAttribute('datetime')||'',text:textOf(q.querySelector('[data-testid="tweetText"]')),...media(q)};}
  const reposted=/reposted|재게시|리포스트/i.test(ctx);
  posts.push({id,url,time:link.querySelector('time').getAttribute('datetime'),author,name:w.name||author,avatar:av,text,...media(a,q),card,quote,
   repostBy:want?(reposted||author!==want?want:''):(reposted?ctx.replace(/\s*(reposted|님이 재게시함|재게시함|님이 리포스트함|리포스트함)\s*$/i,'').trim():''),pinned:/Pinned|고정/i.test(ctx)});}
 const title=document.title.replace(/\s*\/\s*X\s*$/,'').replace(/^\(\d+\)\s*/,''),tm=title.match(/^(.+?)\s*\(@/);const pav=[...document.querySelectorAll('a[href$="/photo"] img')].find(i=>!i.closest('article'));
 return {posts,name:want?(tm?tm[1]:''):title,avatar:pav?.src||''};})()"#;
const SCRIPT_THREADS: &str = r#"(()=>{const want="__want__",body=document.body?.innerText||'';
 if(/^\/(accounts\/)?login/.test(location.pathname))return {error:L10N('en103.main.social.thLogin'),code:'login'};
 if(/Try Again Later|Rate limit/i.test(body))return {error:L10N('en103.main.social.thRate'),code:'rate'};
 if(/Sorry, this page isn.t available|페이지를 사용할 수 없습니다/.test(body))return {error:L10N('en103.main.social.thNoAcc'),code:'missing'};
 if(/This profile is private|비공개 프로필/.test(body)&&!document.querySelector('a[href*="/post/"]'))return {error:L10N('en103.main.social.thPriv'),code:'private'};
 let boxes=[...document.querySelectorAll('[data-pressable-container="true"]')].filter(e=>!e.parentElement.closest('[data-pressable-container="true"]'));
 if(!boxes.length){boxes=[];for(const a of document.querySelectorAll('a[href*="/post/"]')){if(!a.querySelector('time'))continue;let c=a;for(let i=0;i<8&&c.parentElement;i++){const p=c.parentElement;if([...p.querySelectorAll('a[href*="/post/"] time')].length>1)break;c=p;}if(!boxes.includes(c))boxes.push(c);}}
 if(!boxes.length)return {pending:true};
 const junk=/^(\d+[smhdw]|\d+(초|분|시간|일|주)( 전)?|\d{1,2}\/\d{1,2}\/\d{2,4}|\d{4}-\d{1,2}-\d{1,2}|\d{4}\. ?\d{1,2}\. ?\d{1,2}\.?|Pinned|고정됨|Translate|See translation|번역 보기|번역하기|Author|작성자|·|[\d,.]+[KkMm만천]?|More|Like|Reply|Repost|Share|Quote|인용)$/;
 const postId=a=>(a.getAttribute('href').match(/\/post\/([^/?#]+)/)||[])[1],authorOf=a=>((a.getAttribute('href').match(/\/@([^/]+)/)||[])[1]||'').toLowerCase();
 const linesOf=(root,skip,names)=>{const lines=[];for(const s of root.querySelectorAll('span[dir="auto"], div[dir="auto"]')){if(skip&&skip.contains(s))continue;if(s.closest('time,a[href*="/post/"],a[href^="/@"]'))continue;const up=s.parentElement?.closest('span[dir="auto"],div[dir="auto"]');if(up&&root.contains(up)&&!(skip&&skip.contains(up)))continue;
   const t=s.innerText.trim().replace(/\n?(번역하기|See translation)$/,'').replace(/ ?\n(@[A-Za-z0-9_.]+)\n ?/g,' $1 ');if(!t||junk.test(t)||names.includes(t.toLowerCase()))continue;if(!lines.includes(t))lines.push(t);}return lines.join('\n');};
 const media=(root,skip)=>{const ok=n=>!skip||!skip.contains(n);
  const images=[...root.querySelectorAll('img')].filter(i=>ok(i)&&!/profile|s150x150|s64x64/.test(i.src)&&!/프로필 사진|profile picture/i.test(i.alt||'')&&(i.naturalWidth||i.width||200)>=100&&!i.closest('a[href^="/@"]:not([href*="/post/"])')).map(i=>i.src).slice(0,4);
  const v=[...root.querySelectorAll('video')].find(ok);return {images,video:v?(v.poster||'poster'):''};};
 const avatarOf=(root,skip)=>[...root.querySelectorAll('img')].find(i=>(!skip||!skip.contains(i))&&(/프로필 사진|profile picture/i.test(i.alt||'')||/s150x150/.test(i.src)))?.src||'';
 const posts=[];for(const b of boxes){const links=[...b.querySelectorAll('a[href*="/post/"]')].filter(x=>x.querySelector('time'));const link=links[0];if(!link)continue;
  const url=new URL(link.getAttribute('href'),location.origin).href,id=postId(link);if(!id)continue;const author=authorOf(link);
  // a quoted post sits inside the box with its own post link; take the largest part around that link that does not hold the main link
  const ql=links.find(x=>postId(x)!==id);let qc=null;if(ql){qc=ql;while(qc.parentElement&&qc.parentElement!==b&&!qc.parentElement.contains(link))qc=qc.parentElement;}
  const qa=ql?authorOf(ql):'',names=[author,want,qa].filter(Boolean);
  const quote=qc?{author:qa,name:qa,time:ql.querySelector('time')?.getAttribute('datetime')||'',url:new URL(ql.getAttribute('href'),location.origin).href,text:linesOf(qc,null,names),...media(qc)}:null;
  posts.push({id,url,time:link.querySelector('time').getAttribute('datetime'),author,name:author,avatar:avatarOf(b,qc),text:linesOf(b,qc,names),...media(b,qc),card:null,quote,
   repostBy:want&&author&&author!==want?want:'',pinned:/Pinned|고정됨/.test(b.innerText.slice(0,120))});}
 const og=document.querySelector('meta[property="og:title"]')?.content||document.title,name=((og.match(/^(.+?)\s*[(（]@/)||[])[1]||'').replace(/님$/,'');
 const av=document.querySelector('meta[property="og:image"]')?.content||'';
 return {posts,name,avatar:av};})()"#;
