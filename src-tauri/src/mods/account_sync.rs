//! 4.2.0: keeps bookmarks, memos, drawings ... in step through the member's Penny Chart account (the web version's account).
//! `account:status | login | logout | pull | push | base | saveBase`. The app works without an account; only this needs one.
//! The page derives the proof from the password (renderer/account-sync.mjs), so the password never reaches this process or the server.
//! The session token is kept encrypted (Windows DPAPI) in userData/account-sync.json and is never given to the page.
//! userData/account-sync-base.json: what this PC and the account last agreed on, for merging. No keys, accounts or orders go here.
use super::market_common::{arg, envelope, secure, write_replace};
use crate::ipc::{Ctx, Router};
use penny_core::http::{send, Request, Response};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

const SITE: &str = "https://penny-chart.dorytossy.workers.dev";
const COOKIE: &str = "__Host-penny_session";
/// the error texts are codes: the page shows them in its own language
const SIGNED_OUT: &str = "not_signed_in";

fn site() -> String {
    // the self-checks talk to a local test server; an installed app always uses the real one
    if cfg!(feature = "dev-control") {
        if let Ok(v) = std::env::var("PENNY_ACCOUNT_URL") {
            if v.starts_with("http://localhost:") || v.starts_with("http://127.0.0.1:") {
                return v;
            }
        }
    }
    SITE.into()
}

struct Svc {
    file: PathBuf,
    base: PathBuf,
    config: Mutex<Value>,
    gate: tokio::sync::Mutex<()>,
}
static SVC: OnceLock<Arc<Svc>> = OnceLock::new();

fn token_of(cookies: &[String]) -> Option<String> {
    cookies.iter().find_map(|c| {
        let v = c.split(';').next()?.trim().strip_prefix(COOKIE)?.strip_prefix('=')?;
        (v.len() == 43 && v.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')).then(|| v.to_string())
    })
}
fn read(file: &std::path::Path) -> Value {
    std::fs::read(file).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(Value::Null)
}

impl Svc {
    fn load(dir: &std::path::Path) -> Svc {
        let file = dir.join("account-sync.json");
        Svc { config: Mutex::new(read(&file)), base: dir.join("account-sync-base.json"), file, gate: tokio::sync::Mutex::new(()) }
    }
    fn save(&self, v: Value) -> Result<(), String> {
        write_replace(&self.file, v.to_string().as_bytes())?;
        *self.config.lock().unwrap() = v;
        Ok(())
    }
    /// (uid, token) while signed in
    fn session(&self) -> Option<(i64, String)> {
        let c = self.config.lock().unwrap().clone();
        let token = secure::decrypt(c.get("tokenEncrypted")?.as_str()?);
        (!token.is_empty()).then_some((c.get("uid")?.as_i64()?, token))
    }
    fn status(&self) -> Value {
        let c = self.config.lock().unwrap().clone();
        let on = self.session().is_some();
        json!({"signedIn": on, "id": c.get("id"), "uid": if on { c.get("uid").cloned() } else { None }, "site": site()})
    }
    fn sign_out_here(&self) -> Result<(), String> {
        let id = self.config.lock().unwrap().get("id").cloned();
        self.save(json!({"id": id}))
    }
    async fn call(&self, method: &str, path: &str, body: Option<Value>, session: Option<&(i64, String)>) -> Result<Response, String> {
        let base = site();
        let mut r = Request { method: method.into(), url: format!("{base}{path}"), timeout_ms: 30_000, no_redirect: true, ..Default::default() }.header("accept", "application/json").header("origin", &base);
        if let Some(b) = body {
            r = r.header("content-type", "application/json");
            r.body = Some(b.to_string().into_bytes());
        }
        if let Some((uid, token)) = session {
            r = r.header("cookie", format!("{COOKIE}={token}")).header("x-penny-workspace-uid", uid.to_string());
        }
        let res = send(r).await.map_err(|_| "network".to_string())?;
        if res.ok() {
            return Ok(res);
        }
        let code = res.json().ok().and_then(|v| v.get("error").and_then(|e| e.as_str()).map(String::from));
        let code = code.unwrap_or_else(|| if res.status == 403 || res.status == 451 { "blocked".into() } else { "server".into() });
        if code == SIGNED_OUT && session.is_some() {
            self.sign_out_here()?; // ended on another device or expired
        }
        Err(code)
    }
    async fn login(&self, p: &Value) -> Result<Value, String> {
        let text = |k: &str| p.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
        if !secure::available() {
            return Err("secure_storage".into());
        }
        let res = self.call("POST", "/api/account/login", Some(json!({"id": text("id"), "proof": text("proof")})), None).await?;
        let body = res.json().map_err(|_| "server".to_string())?;
        let (Some(token), Some(uid)) = (token_of(&res.set_cookies), body.get("uid").and_then(|v| v.as_i64())) else { return Err("server".into()) };
        self.save(json!({"id": body.get("id"), "uid": uid, "tokenEncrypted": secure::encrypt(&token)?}))?;
        let mut s = self.status();
        s["termsNeeded"] = json!(body.get("termsNeeded") == Some(&Value::Bool(true)));
        Ok(s)
    }
    async fn logout(&self) -> Result<Value, String> {
        if let Some(s) = self.session() {
            // offline: this PC still forgets the token
            let _ = self.call("POST", "/api/account/logout", Some(json!({})), Some(&s)).await;
        }
        self.sign_out_here()?;
        Ok(self.status())
    }
    /// a reply only counts for the account that asked: the member may have changed while the request ran
    async fn synced(&self, method: &str, path: &str, body: Option<Value>) -> Result<Value, String> {
        let s = self.session().ok_or(SIGNED_OUT)?;
        let v = self.call(method, path, body, Some(&s)).await?.json().map_err(|_| "server".to_string())?;
        if v.get("uid").and_then(|x| x.as_i64()) != Some(s.0) || self.session().map(|x| x.0) != Some(s.0) {
            return Err("server".into());
        }
        Ok(v)
    }
}

pub fn register(r: &mut Router, ctx: &Arc<Ctx>) {
    let svc = SVC.get_or_init(|| Arc::new(Svc::load(&ctx.user_data))).clone();
    for ch in ["account:status", "account:login", "account:logout", "account:pull", "account:push", "account:base", "account:saveBase"] {
        let svc = svc.clone();
        r.handle(ch, move |c| {
            let svc = svc.clone();
            async move {
                let p = arg(&c, 0);
                Ok(envelope(match ch {
                    "account:status" => Ok(svc.status()),
                    "account:base" => Ok(read(&svc.base)),
                    "account:saveBase" => write_replace(&svc.base, p.to_string().as_bytes()).map(|_| Value::Bool(true)),
                    _ => {
                        let _one = svc.gate.lock().await;
                        match ch {
                            "account:login" => svc.login(&p).await,
                            "account:logout" => svc.logout().await,
                            "account:pull" => svc.synced("GET", &format!("/api/sync?since={}", p.as_u64().unwrap_or(0)), None).await,
                            _ => svc.synced("PUT", "/api/sync", Some(json!({"items": p}))).await,
                        }
                    }
                }))
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn session_cookie() {
        let t = "A".repeat(43);
        assert_eq!(token_of(&["x=1".into(), format!("{COOKIE}={t}; Path=/; Secure")]), Some(t));
        assert_eq!(token_of(&[format!("{COOKIE}=; Max-Age=0")]), None);
    }
}
