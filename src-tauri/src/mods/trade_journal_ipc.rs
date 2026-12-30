//! Port of `trade-journal-ipc.cjs` (`registerJournal`): channels `journal:list`, `journal:sync`, `journal:note`
//! (`{ok:true,data}` or the one generic `{ok:false,error:{message}}`), the journal file `trade-journal-v1.json` in userData
//! sealed with the host's safeStorage (DPAPI), and the sync job (one at a time, 55 s result cache unless `backfill`).
//!
//! Sources: Toss = `toss_backend::executions_with(trade_journal::from_toss, trade_journal::hash)` (registerToss's
//! `executions`); brokers = the hook set with `set_broker_executions` (broker-backend's `executions({backfill})`):
//! STAGE10-TODO(broker): broker_backend must call `set_broker_executions` when it lands; until then the JS
//! `brokers?.executions?.()` is undefined (no broker report, like a brokers object without executions).
//! Lock: `security::locked()` (JS `app.openalgoSecurity?.locked`).
//! Contract-test switches (headless harness + PENNY_S10_TEST=1 only): `PENNY_JOURNAL_FAKE_SECURE=1` (safeStorage =
//! `sync_common::FakeSecure`, "fake:"+text), `__test:journal-clock` (Date.now), `__test:journal-lock`,
//! `__test:journal-brokers` (scripted broker executions, calls logged).
use super::desk_services::{get, Fut};
use super::main_locale::l;
use super::trade_journal::TradeJournal;
use crate::ipc::{Ctx, Router};
use futures_util::future::{FutureExt as _, Shared};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex, OnceLock};

/// `executions({backfill})` -> batches `[{records, warnings}]`; Ok(None) = the JS value `undefined`.
pub type ExecFn = Arc<dyn Fn(Value) -> Fut<Result<Option<Value>, String>> + Send + Sync>;

static BROKERS: Mutex<Option<ExecFn>> = Mutex::new(None);
/// broker-backend's `executions` (registerBrokers' return, given to registerJournal as `brokers`).
pub fn set_broker_executions(f: Option<ExecFn>) {
    *BROKERS.lock().unwrap() = f;
}

static TEST_NOW: Mutex<Option<f64>> = Mutex::new(None);
static TEST_LOCK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn harness_test(ctx: &Ctx) -> bool {
    ctx.app.is_none() && super::sync_common::test_mode()
}
/// `Date.now()`
pub fn now() -> f64 {
    TEST_NOW.lock().unwrap().unwrap_or_else(super::market_common::now_ms)
}
/// contract test: the JS test's `app.openalgoSecurity.locked`
pub fn set_test_lock(v: bool) {
    TEST_LOCK.store(v, std::sync::atomic::Ordering::SeqCst);
}
pub fn locked() -> bool {
    super::security::locked() || TEST_LOCK.load(std::sync::atomic::Ordering::SeqCst)
}

type Job = Shared<Fut<Result<Value, String>>>;
struct State {
    journal: Arc<TradeJournal>,
    job: Mutex<Option<Job>>,
    /// (last, lastResult)
    last: Mutex<(f64, Option<Value>)>,
}
static STATE: OnceLock<Arc<State>> = OnceLock::new();

fn state(ctx: &Ctx) -> Arc<State> {
    STATE
        .get_or_init(|| {
            let secure: Arc<dyn super::sync_common::Secure> = if harness_test(ctx) && std::env::var("PENNY_JOURNAL_FAKE_SECURE").as_deref() == Ok("1") {
                Arc::new(super::sync_common::FakeSecure)
            } else {
                Arc::new(super::sync_common::Dpapi)
            };
            Arc::new(State {
                journal: Arc::new(TradeJournal {
                    file: ctx.user_data.join("trade-journal-v1.json"),
                    secure,
                    locked: Arc::new(locked),
                    clock: Arc::new(now),
                    uuid: Arc::new(super::sync_common::random_uuid),
                    turn: Mutex::new(()),
                }),
                job: Mutex::new(None),
                last: Mutex::new((0.0, None)),
            })
        })
        .clone()
}

/// The journal itself (for other Rust modules).
pub fn journal(ctx: &Ctx) -> Arc<TradeJournal> {
    state(ctx).journal.clone()
}

fn toss_executions() -> Fut<Result<Option<Value>, String>> {
    Box::pin(async {
        let from = |o: &Value, a: &Value| super::trade_journal::from_toss(o, a);
        super::toss_backend::executions_with(&from, &super::trade_journal::hash).await.map(Some).map_err(|e| e.message)
    })
}

/// `for (const x of v)` over a batch list / warnings: arrays, strings (code points); falsy -> nothing.
fn iter_of(v: Option<&Value>) -> Result<Vec<Value>, String> {
    match v {
        None | Some(Value::Null) => Ok(vec![]),
        Some(x) if !super::hub_common::truthy(Some(x)) => Ok(vec![]),
        Some(Value::Array(a)) => Ok(a.clone()),
        Some(Value::String(s)) => Ok(s.chars().map(|c| json!(c.to_string())).collect()),
        Some(_) => Err("is not iterable".into()),
    }
}

async fn run_sync(st: Arc<State>, backfill: Value) -> Result<Value, String> {
    let broker = BROKERS.lock().unwrap().clone();
    let arg = json!({ "backfill": backfill });
    let broker_fut: Fut<Result<Option<Value>, String>> = match broker {
        Some(f) => f(arg),
        None => Box::pin(async { Ok(None) }),
    };
    // Promise.allSettled([toss.executions({backfill}), brokers.executions({backfill})])
    let (toss, brokers) = futures_util::future::join(toss_executions(), broker_fut).await;
    let mut reports: Vec<Value> = vec![];
    let (mut added, mut updated) = (0f64, 0f64);
    let mut any = false;
    for (i, result) in [toss, brokers].into_iter().enumerate() {
        let value = match result {
            Err(_) => {
                reports.push(json!(l(if i > 0 { "en103.main.journal.brokerFail" } else { "en103.main.journal.tossFail" })));
                continue;
            }
            Ok(v) => v,
        };
        if let Some(v) = &value {
            let len = match v {
                Value::Array(a) => a.len(),
                Value::String(s) => s.len(),
                other => usize::from(super::hub_common::truthy(get(other, "length"))),
            };
            any |= len > 0;
        }
        for batch in iter_of(value.as_ref())? {
            if batch.is_null() {
                return Err("Cannot read properties of null (reading 'records')".into());
            }
            let records = get(&batch, "records").filter(|v| super::hub_common::truthy(Some(v))).cloned().unwrap_or(json!([]));
            let merged = st.journal.merge(&records)?;
            added += merged["added"].as_f64().unwrap_or(0.0);
            updated += merged["updated"].as_f64().unwrap_or(0.0);
            reports.extend(iter_of(get(&batch, "warnings"))?);
        }
    }
    if !any {
        reports.push(json!(l("en103.main.journal.noAccount")));
    }
    // [...new Set(reports)]: primitives by value, objects by identity (never equal)
    let mut uniq: Vec<Value> = vec![];
    for r in reports {
        if !(r.is_object() || r.is_array()) && uniq.contains(&r) {
            continue;
        }
        uniq.push(r);
    }
    let at = now();
    let result = json!({"added": super::hub_common::num(added), "updated": super::hub_common::num(updated), "reports": uniq, "at": super::hub_common::num(at)});
    *st.last.lock().unwrap() = (at, Some(result.clone()));
    Ok(result)
}

/// `sync({backfill=false}={})`
pub async fn sync(ctx: &Ctx, input: &Value) -> Result<Value, String> {
    let st = state(ctx);
    let backfill = get(input, "backfill").cloned().unwrap_or(json!(false));
    let existing = st.job.lock().unwrap().clone();
    if let Some(job) = existing {
        return job.await;
    }
    if !super::hub_common::truthy(Some(&backfill)) {
        let (last, result) = st.last.lock().unwrap().clone();
        if let Some(r) = result {
            if now() - last < 55000.0 {
                return Ok(r);
            }
        }
    }
    let fut: Fut<Result<Value, String>> = Box::pin(run_sync(st.clone(), backfill));
    let job = fut.shared();
    *st.job.lock().unwrap() = Some(job.clone());
    let r = job.await;
    *st.job.lock().unwrap() = None;
    r
}

pub fn register(r: &mut Router, ctx: &Arc<Ctx>) {
    fn handle(r: &mut Router, ch: &'static str, f: fn(Arc<Ctx>, Value) -> Fut<Result<Value, String>>) {
        r.handle(ch, move |c| {
            let input = super::toss_api::unwrap_keep(c.args.first().cloned().unwrap_or_else(crate::ipc::undef));
            let input = if super::hub_common::truthy(Some(&input)) { input } else { json!({}) };
            let ctx = c.ctx.clone();
            async move {
                let fail = json!({"ok": false, "error": {"message": l("en103.main.journal.fail")}});
                if locked() {
                    return Ok(fail);
                }
                Ok(match f(ctx, input).await {
                    Ok(d) => json!({"ok": true, "data": crate::ipc::wrap(d)}),
                    Err(_) => fail,
                })
            }
        });
    }
    handle(r, "journal:list", |ctx, _| Box::pin(async move { state(&ctx).journal.list() }));
    handle(r, "journal:sync", |ctx, input| Box::pin(async move { sync(&ctx, &input).await }));
    handle(r, "journal:note", |ctx, input| Box::pin(async move { state(&ctx).journal.note(get(&input, "id"), get(&input, "note")) }));
    if harness_test(ctx) {
        register_test(r);
    }
}

/// Test-only hooks (headless harness + PENNY_S10_TEST=1), mirrored by the JS fakes in rust-host/tests/contract-s10-journal.cjs.
fn register_test(r: &mut Router) {
    static BROKER_LOG: Mutex<Vec<Value>> = Mutex::new(Vec::new());
    r.handle("__test:journal-clock", |c| async move {
        *TEST_NOW.lock().unwrap() = c.arg(0).as_f64();
        Ok(Value::Null)
    });
    r.handle("__test:journal-lock", |c| async move {
        set_test_lock(c.arg(0).as_bool().unwrap_or(false));
        Ok(Value::Null)
    });
    // script: null = no executions function; {value, delay?} resolves (value undefined when absent); {error} rejects
    r.handle("__test:journal-brokers", |c| async move {
        let script = c.arg(0).clone();
        BROKER_LOG.lock().unwrap().clear();
        if script.is_null() {
            set_broker_executions(None);
            return Ok(Value::Null);
        }
        set_broker_executions(Some(Arc::new(move |arg: Value| {
            BROKER_LOG.lock().unwrap().push(arg);
            let script = script.clone();
            Box::pin(async move {
                if let Some(ms) = script.get("delay").and_then(Value::as_u64) {
                    tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
                }
                if let Some(e) = script.get("error") {
                    return Err(crate::jsutil::js_string(e));
                }
                Ok(script.get("value").filter(|v| !crate::ipc::is_undef(v)).map(|v| super::toss_api::unwrap_keep(v.clone())))
            })
        })));
        Ok(Value::Null)
    });
    r.handle("__test:journal-brokers-log", |_c| async move { Ok(Value::Array(BROKER_LOG.lock().unwrap().clone())) });
}
