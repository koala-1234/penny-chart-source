//! Port of `grok-engine.cjs`: the xAI chat-completions tool loop (model grok-4.7, at most 8 rounds / 8 calls per
//! round / 24 calls, app function tools only, no screenshot). HTTP goes through `penny_core::http` (180 s timeout);
//! cancelling drops the request future (AbortController).
//! Differences: the error text of a network failure / timeout / invalid JSON body is Rust's (still key-scrubbed and cut
//! to 1500 UTF-16 units); a cancelled run rejects with the locale "cancelled" text (JS: the AbortError, which agent-bridge
//! never shows because the run is marked cancelled). Test hook: with `PENNY_S10_TEST=1` in the headless harness the URL
//! comes from `PENNY_S10_XAI_URL` (local fake server).
use super::ai_common::{js_json, Cancel};
use super::main_locale::t;
use serde_json::{json, Value};
use std::future::Future;
use std::pin::Pin;

pub const MODEL: &str = "grok-4.7";
pub const URL: &str = "https://api.x.ai/v1/chat/completions";

pub type ToolFut = Pin<Box<dyn Future<Output = Result<Option<Value>, String>> + Send>>;

pub struct Run<'a> {
    pub key: String,
    pub prompt: String,
    pub reasoning: String,
    pub tools: &'a [Value],
    pub call_tool: Box<dyn Fn(String, Value) -> ToolFut + Send + Sync + 'a>,
    pub emit: Box<dyn Fn(&str, Value) + Send + Sync + 'a>,
    pub signal: Cancel,
    pub url: String,
}

fn clean(msg: &str, key: &str) -> String {
    let hidden = t("en103.main.grok.keyHidden", &[]);
    let s = if key.is_empty() { msg.to_string() } else { msg.split(key).collect::<Vec<_>>().join(&hidden) };
    crate::jsutil::slice16(&s, 1500)
}

/// `run({key, prompt, reasoning, tools, callTool, emit, signal})`
pub async fn run(r: Run<'_>) -> Result<(), String> {
    if r.key.is_empty() {
        return Err(t("en103.main.grok.xaiKey", &[]));
    }
    if !["", "low", "medium", "high", "xhigh"].contains(&r.reasoning.as_str()) {
        return Err(t("en103.main.grok.reasoning", &[]));
    }
    let signal = r.signal.clone();
    let key = r.key.clone();
    let body = async {
        let r = &r;
        let definitions: Vec<&Value> = r.tools.iter().filter(|t| t["name"] != "screenshot").collect();
        let allowed: Vec<&str> = definitions.iter().filter_map(|t| t["name"].as_str()).collect();
        let fns: Vec<Value> = definitions
            .iter()
            .map(|t| json!({"type": "function", "function": {"name": t["name"], "description": t["description"], "parameters": t["inputSchema"]}}))
            .collect();
        let mut messages = vec![json!({"role": "user", "content": r.prompt})];
        let mut total = 0usize;
        let aborted = || -> Result<(), String> { if r.signal.is_cancelled() { Err("aborted".into()) } else { Ok(()) } };
        for _round in 0..8 {
            aborted()?;
            let mut payload = json!({"model": MODEL, "messages": messages, "stream": false});
            if !r.reasoning.is_empty() {
                payload["reasoning_effort"] = json!(r.reasoning);
            }
            payload["tools"] = json!(fns);
            let req = penny_core::http::Request::post(r.url.clone(), js_json(&payload, None).into_bytes())
                .header("Authorization", format!("Bearer {}", r.key))
                .header("Content-Type", "application/json")
                .timeout(180000);
            let resp = penny_core::http::send(req).await.map_err(|e| format!("{e:#}"))?;
            aborted()?;
            if !resp.ok() {
                return Err(format!("Grok API {}: {}", resp.status, crate::jsutil::slice16(&resp.text(), 1000)));
            }
            let data: Value = serde_json::from_slice(&resp.body).map_err(|e| e.to_string())?;
            let message = data.get("choices").and_then(|c| c.get(0)).and_then(|c| c.get("message")).filter(|m| !m.is_null()).cloned();
            let Some(message) = message else { return Err(t("en103.main.grok.respFormat", &[])) };
            let content = message.get("content").cloned();
            if super::ai_common::truthy(content.as_ref()) {
                (r.emit)("text", content.clone().unwrap());
            }
            let calls = message.get("tool_calls").filter(|c| super::ai_common::truthy(Some(c))).cloned().unwrap_or(json!([]));
            let n = match &calls {
                Value::Array(a) => a.len(),
                Value::String(s) => crate::jsutil::len16(s),
                _ => 0,
            };
            if n == 0 {
                return Ok(());
            }
            let Some(list) = calls.as_array().filter(|a| a.len() <= 8 && total + a.len() <= 24) else {
                return Err(t("en103.main.grok.toolLimit", &[]));
            };
            let c = if super::ai_common::truthy(content.as_ref()) { content.clone().unwrap() } else { Value::Null };
            messages.push(json!({"role": "assistant", "content": c, "tool_calls": calls.clone()}));
            for call in list {
                aborted()?;
                total += 1;
                let f = call.get("function");
                let name = f.and_then(|f| f.get("name")).and_then(|n| n.as_str()).unwrap_or("");
                if !allowed.contains(&name) || !call.get("id").is_some_and(|i| i.is_string()) {
                    return Err(t("en103.main.grok.toolDenied", &[]));
                }
                let raw = f.and_then(|f| f.get("arguments")).filter(|a| super::ai_common::truthy(Some(a))).cloned().unwrap_or(json!("{}"));
                let Some(raw) = raw.as_str().filter(|s| crate::jsutil::len16(s) <= 50000) else {
                    return Err(t("en103.main.grok.inputBig", &[]));
                };
                let args: Value = serde_json::from_str(raw).map_err(|_| t("en103.main.grok.inputFormat", &[]))?;
                if !args.is_object() {
                    return Err(t("en103.main.grok.inputObject", &[]));
                }
                (r.emit)("status", json!(t("en103.main.grok.toolUse", &[("name", name.to_string())])));
                // never retried locally, particularly an order with an uncertain result
                let result = match (r.call_tool)(name.to_string(), args).await {
                    Ok(v) => v.unwrap_or(Value::Null),
                    Err(e) => json!({"error": clean(&e, &r.key)}),
                };
                aborted()?;
                messages.push(json!({"role": "tool", "tool_call_id": call["id"], "content": crate::jsutil::slice16(&js_json(&result, None), 100000)}));
            }
        }
        Err(t("en103.main.grok.toolLong", &[]))
    };
    let out = tokio::select! {
        v = body => v,
        _ = signal.cancelled() => Err("aborted".into()),
    };
    match out {
        Ok(()) => Ok(()),
        Err(_) if signal.is_cancelled() => Err(t("en103.main.grok.cancelled", &[])),
        Err(e) => Err(clean(&e, &key)),
    }
}
