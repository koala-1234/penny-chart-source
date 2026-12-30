//! Port of the queue part of `api-scheduler.cjs` (drop-in `rust-host/proxy/api-scheduler.cjs`): one FIFO-by-priority queue per
//! Toss rate-limit group, the pacing gap, 429 back-off (GET replayed up to 3 times, orders never), X-RateLimit-* headers,
//! metrics. Group table / gaps / retry delay: `penny_core::api_scheduler`.
use super::hub_common::{now_ms, ApiErr, BoxFut};
use penny_core::api_scheduler::{group_for, group_gap, retry_delay};
use penny_core::http::Response;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

pub type Op = Arc<dyn Fn() -> BoxFut<Result<Response, ApiErr>> + Send + Sync>;

struct Job {
    priority: f64,
    method: String,
    op: Op,
    tx: tokio::sync::oneshot::Sender<Result<Response, ApiErr>>,
}
struct Group {
    name: String,
    jobs: Vec<Job>,
    running: bool,
    next_at: f64,
    gap: f64,
}

#[derive(Default, Clone, Copy)]
pub struct Metrics {
    pub requests: f64,
    pub rate_limits: f64,
    pub retries: f64,
    pub network_ms: f64,
    pub network_max_ms: f64,
}

pub struct ApiScheduler {
    groups: Mutex<HashMap<String, Arc<Mutex<Group>>>>,
    pub metrics: Mutex<Metrics>,
    now: Arc<dyn Fn() -> f64 + Send + Sync>,
    sleep: Arc<dyn Fn(f64) -> BoxFut<()> + Send + Sync>,
}

impl Default for ApiScheduler {
    fn default() -> Self {
        Self::new(Arc::new(now_ms), Arc::new(|ms| Box::pin(async move { tokio::time::sleep(std::time::Duration::from_millis(ms.max(0.0).ceil() as u64)).await })))
    }
}

impl ApiScheduler {
    pub fn new(now: Arc<dyn Fn() -> f64 + Send + Sync>, sleep: Arc<dyn Fn(f64) -> BoxFut<()> + Send + Sync>) -> ApiScheduler {
        ApiScheduler { groups: Mutex::new(HashMap::new()), metrics: Mutex::new(Metrics::default()), now, sleep }
    }
    pub fn metrics_json(&self) -> Value {
        let m = *self.metrics.lock().unwrap();
        json!({"requests": m.requests, "rateLimits": m.rate_limits, "retries": m.retries, "networkMs": m.network_ms, "networkMaxMs": m.network_max_ms})
    }

    /// run(apiPath, method, operation, {priority})
    pub async fn run(self: &Arc<Self>, api_path: &str, method: &str, op: Op, priority: f64) -> Result<Response, ApiErr> {
        let name = if method == "POST" && api_path.starts_with("/api/v1/orders") { "ORDER".to_string() } else { group_for(api_path).to_string() };
        let group = self.groups.lock().unwrap().entry(name.clone()).or_insert_with(|| Arc::new(Mutex::new(Group { name: name.clone(), jobs: vec![], running: false, next_at: 0.0, gap: group_gap(&name) }))).clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let start = {
            let mut g = group.lock().unwrap();
            g.jobs.push(Job { priority, method: method.to_string(), op, tx });
            if g.running {
                false
            } else {
                g.running = true;
                true
            }
        };
        if start {
            let me = self.clone();
            tokio::spawn(async move { me.drain(group).await });
        }
        rx.await.unwrap_or_else(|_| Err(ApiErr::new("scheduler stopped")))
    }

    async fn drain(self: Arc<Self>, group: Arc<Mutex<Group>>) {
        loop {
            let job = {
                let mut g = group.lock().unwrap();
                if g.jobs.is_empty() {
                    g.running = false;
                    return;
                }
                // stable: the first job with the highest priority (FIFO among equals)
                let mut best = 0;
                for (i, j) in g.jobs.iter().enumerate() {
                    if j.priority > g.jobs[best].priority {
                        best = i;
                    }
                }
                g.jobs.remove(best)
            };
            let r = self.execute(&group, &job.method, &job.op).await;
            let _ = job.tx.send(r);
        }
    }

    async fn execute(&self, group: &Arc<Mutex<Group>>, method: &str, op: &Op) -> Result<Response, ApiErr> {
        let mut attempt = 0.0;
        loop {
            let delay = group.lock().unwrap().next_at - (self.now)();
            if delay > 0.0 {
                (self.sleep)(delay).await;
            }
            {
                let mut g = group.lock().unwrap();
                g.next_at = (self.now)() + g.gap;
            }
            self.metrics.lock().unwrap().requests += 1.0;
            let started = (self.now)();
            let response = op().await?;
            let wire = (self.now)() - started;
            {
                let mut m = self.metrics.lock().unwrap();
                m.network_ms += wire;
                m.network_max_ms = m.network_max_ms.max(wire);
            }
            let name = group.lock().unwrap().name.clone();
            let limit: f64 = response.header("x-ratelimit-limit").map(|s| super::hub_common::to_num(Some(&Value::String(s.into())))).unwrap_or(f64::NAN);
            if limit > 0.0 {
                group.lock().unwrap().gap = group_gap(&name).max((1100.0 / limit).ceil());
            }
            if response.status == 429 {
                self.metrics.lock().unwrap().rate_limits += 1.0;
                let now = (self.now)();
                let d = retry_delay(response.header("retry-after"), response.header("x-ratelimit-reset"), now, attempt);
                {
                    let mut g = group.lock().unwrap();
                    g.gap = (3000.0f64).min((g.gap * 1.5).max(350.0));
                    g.next_at = g.next_at.max(now + d);
                }
                if method == "GET" && attempt < 3.0 {
                    self.metrics.lock().unwrap().retries += 1.0;
                    attempt += 1.0;
                    continue;
                }
            }
            if response.header("x-ratelimit-remaining") == Some("0") {
                let reset = response.header("x-ratelimit-reset").map(|s| super::hub_common::to_num(Some(&Value::String(s.into())))).unwrap_or(f64::NAN);
                if reset > 0.0 {
                    let now = (self.now)();
                    let mut g = group.lock().unwrap();
                    g.next_at = g.next_at.max(now + reset * 1000.0 + 100.0);
                }
            }
            return Ok(response);
        }
    }
}
