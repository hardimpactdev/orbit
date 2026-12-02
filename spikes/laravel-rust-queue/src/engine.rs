//! The Gateway engine for `firewall.allow` (PHP: Engine, EngineBus, FirewallEngineFlow, FirewallIntentProjection), on the
//! machine bus: NATS JetStream with the PHP Gateway's streams and consumers.
//!
//! - Admission (crate::firewall) records the bound run and its step with the Operation (`record_start`) and publishes the
//!   start event before the 202 (`publish_start`): the approved chart's durable start. The first transition sets it running.
//! - `engine:consume` (EngineConsumeCommand): the streams, then the `gateway-engine` and `gateway-receipts` push consumers.
//!   A start or deadline event advances the run: a ready step is signed and published to `ORDERS` with its deadline on
//!   `ENGINE` (a JetStream message schedule), and a step past its resend time is sent again with a new nonce. A receipt is
//!   recorded on its step as Engine::record does, then the run advances; at its end FirewallEngineFlow::finish projects the
//!   terminal Operation and rule. Its reconciler (`reconcile_runs`) restarts a stalled run from the persisted intent.
//!
//! The order, its rule input and the receipt are the executor's own types from `orbit-executor-core`:
//! [`orbit_executor_core::order::Payload`], [`orbit_executor_core::ufw::RuleInput`] and
//! [`orbit_executor_core::receipt::Receipt`].
//!
//! In shared-worker mode PHP subscribes to both durable consumers and runs the Node auth callout. It forwards only
//! Rust-owned firewall Operations to the private worker. Rust uses the Gateway NKey to publish to the same bus.
//! This spike implements the firewall flows' single executor step and SQLite transaction semantics.

use std::sync::LazyLock;
use std::time::Duration;

use async_nats::jetstream::{self, consumer, stream};
use futures_util::StreamExt as _;
use orbit_executor_core::ids::Nonce;
use orbit_executor_core::journal::{DONE_RETENTION_MS, Outcome};
use orbit_executor_core::order::{MAX_EXPIRY_AHEAD_MS, Payload, PowerCheck};
use orbit_executor_core::receipt::{Line, Receipt};
use orbit_executor_core::ufw::RuleInput;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::route_engine::{self, Outputs, Step, StepOutput};
use crate::schedule_enable;
use crate::worker_known_hosts;

use crate::activity_http::gateway_db;

/// One writer at a time: PHP's `lockForUpdate` under SQLite's single writer.
pub static WRITER: LazyLock<tokio::sync::Mutex<()>> = LazyLock::new(|| tokio::sync::Mutex::new(()));

const STEP: &str = "ensure-0";
const ACTION: &str = "ufw.ensure_rule";
const BUDGET_MS: i64 = 120_000;
const RESEND_MS: i64 = 10_000;
/// ExecutorOrderSigner::StepExpiresAfterMs; the executor refuses more than MAX_EXPIRY_AHEAD_MS.
const EXPIRES_AFTER_MS: u64 = 8_000;
const RECEIPTS_DELIVER: &str = "orbit.gw.receipts";
const EVENTS_DELIVER: &str = "orbit.gw.events";
static STEP_LINE: LazyLock<pcre2::bytes::Regex> =
    LazyLock::new(|| pcre2::bytes::Regex::new(r"\A(\d+):([A-Za-z0-9._-]{1,100})\z").expect("pattern"));

pub(crate) fn fail(e: impl std::fmt::Display) -> laravel::Error {
    laravel::abort_with(500, e.to_string())
}

pub fn now_ms() -> i64 {
    laravel::time::Timestamp::now().as_millisecond()
}

fn now() -> String {
    laravel::time::Timestamp::now().strftime("%Y-%m-%d %H:%M:%S").to_string()
}

fn now_text() -> String {
    now()
}

fn zulu(ms: i64) -> String {
    laravel::time::Timestamp::from_millisecond(ms).map_or_else(|_| String::new(), |t| t.strftime("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
}

static BUS: tokio::sync::OnceCell<(async_nats::Client, jetstream::Context)> = tokio::sync::OnceCell::const_new();

async fn bus() -> laravel::Result<&'static (async_nats::Client, jetstream::Context)> {
    BUS.get_or_try_init(|| async {
        let url = std::env::var("SPIKE_NATS_URL").map_err(|_| fail("engine.bus_unconfigured"))?;
        let options = match std::env::var_os("SPIKE_NATS_SEED_FILE") {
            Some(path) => {
                let seed = std::fs::read_to_string(path).map_err(|_| fail("engine.bus_key_unreadable"))?;
                async_nats::ConnectOptions::with_nkey(seed.trim().to_owned())
            }
            None => async_nats::ConnectOptions::new(),
        };
        let client = options.connect(url).await.map_err(fail)?;
        let context = jetstream::new(client.clone());
        Ok::<_, laravel::Error>((client, context))
    })
    .await
}

/// EngineBus::setup: the streams, idempotent.
pub async fn setup() -> laravel::Result<()> {
    let (_, js) = bus().await?;
    let limits = |name: &str, subjects: &[&str]| stream::Config {
        name: name.to_owned(),
        subjects: subjects.iter().map(|s| (*s).to_owned()).collect(),
        storage: stream::StorageType::File,
        num_replicas: 1,
        duplicate_window: Duration::from_secs(120),
        max_bytes: 256 * 1024 * 1024,
        ..Default::default()
    };
    let hour = Duration::from_secs(3600);
    let configs = [
        stream::Config { retention: stream::RetentionPolicy::WorkQueue, max_age: hour, ..limits("ORDERS", &["orbit.node.*.orders"]) },
        stream::Config { retention: stream::RetentionPolicy::WorkQueue, max_age: hour, ..limits("RECEIPTS", &["orbit.receipts.*"]) },
        stream::Config { max_age: Duration::from_secs(86_400), allow_message_schedules: true, ..limits("ENGINE", &["orbit.engine.>"]) },
        stream::Config { max_age: hour, max_messages_per_subject: 1, max_message_size: 1024 * 1024, discard: stream::DiscardPolicy::Old,
            allow_direct: true, allow_rollup: true, ..limits("KV_CONTENT", &["$KV.CONTENT.>"]) },
        stream::Config { max_age: Duration::from_secs(300), max_messages_per_subject: 1, discard: stream::DiscardPolicy::Old,
            allow_direct: true, ..limits("KV_NODES", &["$KV.NODES.>"]) },
    ];
    for config in configs {
        js.get_or_create_stream(config).await.map_err(fail)?;
    }
    Ok(())
}

/// EngineBus::ensureNode: the Node's durable order consumer.
async fn ensure_node(node: i64) -> laravel::Result<()> {
    let (_, js) = bus().await?;
    let orders = js.get_stream("ORDERS").await.map_err(fail)?;
    orders
        .get_or_create_consumer(&format!("node-{node}"), consumer::pull::Config {
            durable_name: Some(format!("node-{node}")),
            filter_subject: format!("orbit.node.{node}.orders"),
            ack_policy: consumer::AckPolicy::Explicit,
            ack_wait: Duration::from_secs(5),
            max_deliver: -1,
            deliver_policy: consumer::DeliverPolicy::All,
            ..Default::default()
        })
        .await
        .map_err(fail)?;
    Ok(())
}

async fn publish(subject: String, headers: async_nats::HeaderMap, body: Vec<u8>) -> laravel::Result<()> {
    let (_, js) = bus().await?;
    js.publish_with_headers(subject, headers, body.into()).await.map_err(fail)?.await.map_err(fail)?;
    Ok(())
}

fn headers(pairs: &[(&'static str, String)]) -> async_nats::HeaderMap {
    let mut map = async_nats::HeaderMap::new();
    for (name, value) in pairs {
        map.insert(*name, value.as_str());
    }
    map
}

/// EngineBus::scheduleDeadline: delivered to `orbit.engine.deadline` at the second after `at_ms`.
async fn schedule_deadline(operation: i64, step: &str, sends: i64, at_ms: i64) -> laravel::Result<()> {
    let at = laravel::time::Timestamp::from_second((at_ms + 999).div_euclid(1000)).map_err(fail)?.strftime("%Y-%m-%dT%H:%M:%SZ").to_string();
    publish(format!("orbit.engine.schedule.{operation}.{step}.{sends}"), headers(&[("Nats-Schedule", format!("@at {at}")),
        ("Nats-Schedule-Target", "orbit.engine.deadline".to_owned())]), json!({"operation": operation, "step": step}).to_string().into_bytes())
    .await
}

/// The Node's last report in KV `NODES`, or none.
pub(crate) async fn node_report(node: i64) -> laravel::Result<Value> {
    let (client, _) = bus().await?;
    let reply = client.request(format!("$JS.API.DIRECT.GET.KV_NODES.$KV.NODES.n{node}"), "".into()).await.map_err(fail)?;
    if reply.status.is_some_and(|s| s != async_nats::StatusCode::OK) {
        return Ok(Value::Null);
    }
    Ok(serde_json::from_slice::<Value>(&reply.payload).unwrap_or(Value::Null))
}

async fn node_actions(node: i64) -> laravel::Result<Vec<String>> {
    let report = node_report(node).await?;
    Ok(report["actions"].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect()).unwrap_or_default())
}

/// ExecutorOrderSigner's key: ORBIT_EXECUTOR_SIGNING_KEY, a base64 libsodium Ed25519 secret key (seed and public key).
pub(crate) fn signing_key() -> laravel::Result<ed25519_dalek::SigningKey> {
    use base64::Engine as _;
    let text = std::env::var("ORBIT_EXECUTOR_SIGNING_KEY").map_err(|_| fail("executor.signing_key_missing"))?;
    let bytes = base64::engine::general_purpose::STANDARD.decode(text.trim()).map_err(fail)?;
    let (seed, public) = bytes.split_at_checked(32).filter(|(_, p)| p.len() == 32).ok_or_else(|| fail("executor.signing_key_invalid"))?;
    let key = ed25519_dalek::SigningKey::from_bytes(seed.try_into().map_err(fail)?);
    if key.verifying_key().as_bytes() != public {
        return Err(fail("executor.signing_key_invalid"));
    }
    Ok(key)
}

#[derive(laravel::db::FromRow)]
struct OpRow {
    id: i64,
    kind: String,
    operation_version: i64,
    node_id: Option<i64>,
    target_id: i64,
    target_type: String,
    lock_key: Option<String>,
    input: String,
    state: Option<String>,
    status: String,
    current_step: Option<String>,
    cancel_requested_at: Option<String>,
}

#[derive(laravel::db::FromRow, Clone)]
struct StepRow {
    id: i64,
    name: String,
    node_id: i64,
    action: String,
    target: String,
    after: String,
    status: String,
    sends: i64,
    budget_ms: i64,
    resend_ms: i64,
    first_sent_ms: Option<i64>,
    first_order_expires_ms: Option<i64>,
    resend_at_ms: Option<i64>,
    done_ms: Option<i64>,
    output: Option<String>,
    error_code: Option<String>,
}

const TERMINAL: &[&str] = &["succeeded", "failed", "cancelled", "interrupted"];

async fn operation(tx: &mut laravel::db::AnyTransaction<'_>, id: i64) -> laravel::Result<Option<OpRow>> {
    tx.query("select id, kind, operation_version, node_id, target_id, target_type, lock_key,
        input, state, status, current_step, cancel_requested_at from operations where id = ?")
        .bind(id).select_one_as::<OpRow>().await
}

async fn steps(tx: &mut laravel::db::AnyTransaction<'_>, id: i64) -> laravel::Result<Vec<StepRow>> {
    tx.query("select id, name, node_id, action, target, after, status, sends, budget_ms, resend_ms, first_sent_ms, first_order_expires_ms, resend_at_ms, done_ms, output,
              error_code from operation_engine_steps where operation_id = ? order by id")
        .bind(id)
        .select_as::<StepRow>()
        .await
}

fn state_of(row: &OpRow) -> Value {
    row.state.as_deref().and_then(|s| serde_json::from_str(s).ok()).filter(Value::is_object).unwrap_or_else(|| json!({}))
}

/// Engine::owns: the run this engine bound.
fn owns(row: &OpRow) -> bool {
    let state = state_of(row);
    (matches!(row.kind.as_str(), "firewall.allow" | "firewall.deny" | "firewall.remove")
        || receipt_bound(&row.kind) || route_engine::for_kind(&row.kind))
        && state["engine"]["owner"] == "rust"
        && state["swamp_run_id"] == format!("engine-{}", row.id)
        && (row.kind != worker_known_hosts::KIND || state["engine"]["receipt_plan"] == worker_known_hosts::PLAN)
}

fn receipt_bound(kind: &str) -> bool {
    matches!(kind, schedule_enable::KIND | worker_known_hosts::KIND)
}

fn known_hosts_input(row: &OpRow, state: &Value) -> laravel::Result<worker_known_hosts::Input> {
    let input: worker_known_hosts::Input = serde_json::from_str(&row.input).map_err(fail)?;
    if row.operation_version != 1 || row.target_type != "node"
        || !input.matches(row.node_id, row.target_id, &state["engine"]["deadline_ms"])
    {
        return Err(fail("engine.owner_mismatch"));
    }
    Ok(input)
}

/// OperationStore::change: the fields, and the next sequence.
async fn change(tx: &mut laravel::db::AnyTransaction<'_>, id: i64, fleet: bool, sets: &str, binds: Vec<Value>) -> laravel::Result<()> {
    let sql = format!("update operations set {sets}, sequence = sequence + 1, updated_at = ? where id = ?");
    let mut query = tx.query(laravel::db::sqlx::AssertSqlSafe(sql));
    for value in binds {
        query = match value {
            Value::Null => query.bind(None::<String>),
            Value::Number(n) => query.bind(n.as_i64()),
            Value::String(s) => query.bind(s),
            other => query.bind(other.to_string()),
        };
    }
    query.bind(now()).bind(id).statement().await?;
    crate::firewall_notices::operation(tx, id, false, fleet).await
}

/// A probe's fault point: SPIKE_FAULT lists the points this process fails at (crash tests only).
pub fn fault(point: &str) -> bool {
    std::env::var("SPIKE_FAULT").is_ok_and(|v| v.split(',').any(|p| p == point))
}

/// Aborts the process, with no unwinding and no cleanup, at a listed fault point.
pub fn crash(point: &str) {
    if fault(point) {
        eprintln!("fault: abort at {point}");
        std::process::abort();
    }
}

/// EngineKinds::routes: the kind is on the engine and the Node's executor reported the primitive.
pub async fn routed(node: i64, kind: &str) -> laravel::Result<bool> {
    let listed = std::env::var("ORBIT_ENGINE_KINDS").unwrap_or_default().split(',').any(|k| k.trim() == kind);
    Ok(listed && node_actions(node).await?.iter().any(|a| a == ACTION))
}

/// Engine::start inside the admission transaction (chart step "Record step, start event"): the bound run and its one step
/// commit with the Operation, so the persisted intent alone can start the run again.
pub async fn record_start(tx: &mut laravel::db::AnyTransaction<'_>, id: i64, node: i64) -> laravel::Result<()> {
    let at = now();
    tx.query("insert into operation_engine_steps (operation_id, name, node_id, action, target, after, status, sends, budget_ms, resend_ms,
              on_failure, optional, created_at, updated_at) values (?, ?, ?, ?, ?, '[]', 'pending', 0, ?, ?, 0, 0, ?, ?)")
        .bind(id).bind(STEP).bind(node).bind(ACTION).bind(node.to_string()).bind(BUDGET_MS).bind(RESEND_MS).bind(at.clone()).bind(at.clone())
        .statement()
        .await?;
    let state = json!({"swamp_run_id": format!("engine-{id}"), "engine": {"owner": "rust", "admitted_ms": now_ms(), "finished_ms": null}});
    tx.query("update operations set state = ? where id = ?").bind(state.to_string()).bind(id).statement().await?;
    Ok(())
}

/// EngineBus::publishStart: the start event, `Nats-Msg-Id: start-<id>`, so a republish within the stream's 120 s duplicate
/// window is stored once; after it, a second event finds the run started and changes nothing.
pub async fn publish_start(id: i64) -> laravel::Result<()> {
    if fault("start-publish-lost") {
        return Err(fail("fault: start event not published"));
    }
    publish("orbit.engine.start".into(), headers(&[("Nats-Msg-Id", format!("start-{id}"))]), json!({"operation": id}).to_string().into_bytes()).await?;
    if fault("start-ack-lost") {
        // Published and stored, but the caller cannot know it.
        return Err(fail("fault: start event acknowledgment lost"));
    }
    Ok(())
}

/// The first write of a transaction: the Operation's row, as PHP's `lockForUpdate`. SQLite has one writer, so taking it before
/// any read serializes this transaction against every other process's writes and gives its reads a current snapshot.
async fn claim(tx: &mut laravel::db::AnyTransaction<'_>, id: i64) -> laravel::Result<()> {
    tx.query("update operations set id = id where id = ?").bind(id).statement().await?;
    Ok(())
}

/// Engine::progress: the steps in a Swamp run's progress shape, keyed by name.
fn progress(id: i64, steps: &[StepRow]) -> Value {
    let mut rows = serde_json::Map::new();
    let mut active = serde_json::Map::new();
    for step in steps {
        let Some(first) = step.first_sent_ms else { continue };
        let status = match step.status.as_str() {
            "done" => "succeeded",
            "failed" => "failed",
            _ => "running",
        };
        let finished = if status == "running" { Value::Null } else { step.done_ms.map_or(Value::Null, |ms| json!(zulu(ms))) };
        rows.insert(step.name.clone(), json!({"name": step.name, "job": "engine", "status": status, "started_at": zulu(first), "finished_at": finished}));
        if status == "running" {
            active.insert(step.name.clone(), json!({"step": step.name, "started_at": zulu(first)}));
        }
    }
    json!({"run": format!("engine-{id}"), "seq": steps.iter().map(|s| s.sends).sum::<i64>(), "active": active, "steps": rows})
}

async fn step_update(tx: &mut laravel::db::AnyTransaction<'_>, id: i64, sets: &str, binds: Vec<Value>) -> laravel::Result<()> {
    let sql = format!("update operation_engine_steps set {sets}, updated_at = ? where id = ?");
    let mut query = tx.query(laravel::db::sqlx::AssertSqlSafe(sql));
    for value in binds {
        query = match value {
            Value::Null => query.bind(None::<String>),
            Value::Number(n) => query.bind(n.as_i64()),
            Value::String(s) => query.bind(s),
            other => query.bind(other.to_string()),
        };
    }
    query.bind(now()).bind(id).statement().await?;
    Ok(())
}

impl StepRow {
    fn spec(&self) -> laravel::Result<Step> {
        Ok(Step {
            name: self.name.clone(), node_id: self.node_id, action: self.action.clone(),
            target: self.target.clone(), after: serde_json::from_str(&self.after).map_err(fail)?,
            budget_ms: self.budget_ms, resend_ms: self.resend_ms,
        })
    }
}

struct Dispatch {
    step: StepRow,
    route_input: Option<laravel::Result<Value>>,
}

fn within_replay_window(first_expiry: Option<i64>, next_expiry: i64) -> bool {
    first_expiry.is_none_or(|first| next_expiry <= first - MAX_EXPIRY_AHEAD_MS as i64 + DONE_RETENTION_MS as i64)
}

fn completed_outputs(steps: &[StepRow]) -> Outputs {
    steps.iter().filter(|step| step.status == "done")
        .map(|step| (step.name.clone(), StepOutput { output: step.output.clone(), done_ms: step.done_ms }))
        .collect()
}

async fn reserve_ready_steps(tx: &mut laravel::db::AnyTransaction<'_>, row: &OpRow, deadline: bool, now: i64)
    -> laravel::Result<Vec<Dispatch>>
{
    let mut previous = steps(tx, row.id).await?;
    let input = route_engine::for_kind(&row.kind).then(|| serde_json::from_str::<Value>(&row.input)).transpose().map_err(fail)?;
    let plan = input.as_ref().and_then(|input| route_engine::plan(&row.kind, input));
    let mut outputs = plan.map(|_| completed_outputs(&previous)).unwrap_or_default();
    let mut sends = Vec::new();
    for index in 0..previous.len() {
        let step = &previous[index];
        let spec = step.spec()?;
        let ready = step.status == "pending" && spec.after.iter()
            .all(|dependency| previous.iter().any(|row| row.name == *dependency && row.status == "done"));
        let overdue = deadline && step.status == "sent" && now >= step.resend_at_ms.unwrap_or(i64::MAX);
        if !ready && !overdue {
            continue;
        }
        if receipt_bound(&row.kind) {
            if row.cancel_requested_at.is_some() && step.first_order_expires_ms.is_none() {
                continue;
            }
            if !within_replay_window(step.first_order_expires_ms, now + EXPIRES_AFTER_MS as i64) {
                step_update(tx, step.id, "resend_at_ms = null", vec![]).await?;
                continue;
            }
        }
        let route_input = if let Some(plan) = plan.filter(|_| step.node_id > 0) {
            match route_engine::host_input(&row.kind, plan, &spec, &outputs) {
                Ok(None) => {
                    // Like PHP EngineSkip, settle the step before reserving an order. The graph is
                    // bound in dependency order, so its dependents can proceed in this pass.
                    step_update(tx, step.id, "status = 'done', done_ms = ?, output = 'not needed'", vec![json!(now)]).await?;
                    outputs.insert(step.name.clone(), StepOutput { output: Some("not needed".into()), done_ms: Some(now) });
                    previous[index].status = "done".into();
                    continue;
                }
                Ok(Some(input)) => Some(Ok(input)),
                Err(error) => Some(Err(error)),
            }
        } else {
            None
        };
        let first = step.first_sent_ms.unwrap_or(now);
        let resend_at = now + step.resend_ms;
        // Compare and set on the state this transaction read: a concurrent advance that moved the step first wins.
        let moved = tx
            .query("update operation_engine_steps set status = 'sent', sends = sends + 1, first_sent_ms = ?, resend_at_ms = ?, updated_at = ?
                    where id = ? and status = ? and sends = ?")
            .bind(first).bind(resend_at).bind(now_text()).bind(step.id).bind(&step.status).bind(step.sends)
            .statement().await?.rows_affected();
        if moved == 1 {
            sends.push(Dispatch {
                step: StepRow { status: "sent".into(), sends: step.sends + 1, first_sent_ms: Some(first), resend_at_ms: Some(resend_at), ..step.clone() },
                route_input,
            });
        }
    }
    Ok(sends)
}

/// Engine::advance: persist ready steps together before performing any external work.
pub async fn advance(id: i64, deadline: bool) -> laravel::Result<()> {
    let mut sends = Vec::new();
    let end;
    {
        let _writer = WRITER.lock().await;
        let db = gateway_db()?;
        let mut tx = db.begin().await?;
        claim(&mut tx, id).await?;
        let Some(row) = operation(&mut tx, id).await? else { return Ok(()) };
        if crate::local_operation::for_kind(&row.kind) {
            crate::local_operation::settle(&mut tx, id, deadline).await?;
            tx.commit().await?;
            return Ok(());
        }
        if !owns(&row) {
            return Err(fail("engine.owner_mismatch"));
        }
        if TERMINAL.contains(&row.status.as_str()) {
            return Ok(());
        }
        let mut state = state_of(&row);
        if !state["engine"]["finished_ms"].is_null() {
            tx.commit().await?;
            drop(_writer);
            return finish(id).await;
        }
        let now = now_ms();
        let receipt_bound = receipt_bound(&row.kind);
        let bound_steps = steps(&mut tx, id).await?;
        let mut within_scope = true;
        if row.kind == worker_known_hosts::KIND {
            let input = known_hosts_input(&row, &state)?;
            let [write, read] = bound_steps.as_slice() else { return Err(fail("engine.plan_invalid")) };
            if row.lock_key.as_deref() != Some(input.hold().as_str())
                || write.name != worker_known_hosts::WRITE || !input.matches_step(&write.spec()?)
                || read.name != worker_known_hosts::VERIFY || !input.matches_step(&read.spec()?)
            {
                return Err(fail("engine.plan_invalid"));
            }
            within_scope = now + EXPIRES_AFTER_MS as i64 <= input.deadline();
            if !within_scope && row.cancel_requested_at.is_none() {
                expire_known_hosts(&mut tx, write, read, now).await?;
            }
            state["engine"]["start_pending"] = json!(false);
        }
        if row.status == "queued" {
            // The durable plan and run ID already exist. Record when the worker actually begins,
            // takes responsibility for dispatch, and starts the bound engine plan, as PHP does.
            change(&mut tx, id, true, "status = 'running', started_at = ?", vec![json!(now_text())]).await?;
            change(&mut tx, id, false, "dispatched_at = ?", vec![json!(now_text())]).await?;
            state["engine"]["started_ms"] = json!(now);
            change(&mut tx, id, false, "state = ?", vec![state.clone()]).await?;
        }
        for step in bound_steps {
            if row.kind == schedule_enable::KIND && step.action == schedule_enable::RETIRED && matches!(step.status.as_str(), "pending" | "sent") {
                step_update(&mut tx, step.id, "status = 'failed', done_ms = ?, error_code = 'schedule.apply_failed'", vec![json!(now)]).await?;
            } else if !receipt_bound && step.status == "sent" && step.first_sent_ms.is_some_and(|first| now - first > step.budget_ms) {
                step_update(&mut tx, step.id, "status = 'failed', done_ms = ?, error_code = 'engine.step_budget_exceeded'", vec![json!(now)]).await?;
            }
        }
        let failed = steps(&mut tx, id).await?.iter().any(|s| s.status == "failed");
        if !failed && within_scope && (row.cancel_requested_at.is_none() || receipt_bound) {
            sends = reserve_ready_steps(&mut tx, &row, deadline, now).await?;
        }
        let all = steps(&mut tx, id).await?;
        end = if all.iter().any(|s| s.status == "failed") {
            Some("failed")
        } else if all.iter().all(|s| s.status == "done") {
            Some("succeeded")
        } else if row.cancel_requested_at.is_some()
            && !(receipt_bound && all.iter().any(|s| s.status == "sent" && s.first_order_expires_ms.is_some()
                && (row.kind != worker_known_hosts::KIND || s.name == worker_known_hosts::WRITE))) {
            Some("cancelled")
        } else {
            None
        };
        if end.is_some() {
            state["engine"]["finished_ms"] = json!(now);
            sends.clear();
        }
        state["native_progress"] = progress(id, &all);
        let current = if end.is_some() { Value::Null } else { sends.last().map_or_else(|| json!(row.current_step), |dispatch| json!(dispatch.step.name)) };
        change(&mut tx, id, false, "state = ?, current_step = ?", vec![state, current]).await?;
        tx.commit().await?;
    }
    if !sends.is_empty() {
        crash("crash-after-send-commit");
    }
    if !sends.is_empty() && send(id, sends).await? {
        return Box::pin(advance(id, false)).await;
    }
    if end.is_some() {
        return finish(id).await;
    }
    Ok(())
}

// A claimed mutation can outlive admission. Only a never-published mutation or the read after a settled
// write can time out locally. A receipt can still settle the write after its publication window closes.
async fn expire_known_hosts(tx: &mut laravel::db::AnyTransaction<'_>, write: &StepRow, read: &StepRow, now: i64) -> laravel::Result<()> {
    let step = if write.status == "done" {
        read
    } else if write.first_order_expires_ms.is_none() {
        write
    } else {
        return Ok(());
    };
    if matches!(step.status.as_str(), "pending" | "sent") {
        step_update(tx, step.id, "status='failed', done_ms=?, error_code='operation.timed_out'", vec![json!(now)]).await?;
    }
    Ok(())
}

/// Engine::send: the deadline first, then the signed order. An order that cannot be made fails its step; a publish that
/// fails returns it to pending and fails the event, which comes back.
async fn send(id: i64, sends: Vec<Dispatch>) -> laravel::Result<bool> {
    let (input, outputs, kind, known_hosts) = {
        let mut tx = gateway_db()?.begin().await?;
        let row = operation(&mut tx, id).await?.ok_or_else(|| fail("engine.operation_missing"))?;
        let outputs = if route_engine::for_kind(&row.kind) {
            completed_outputs(&steps(&mut tx, id).await?)
        } else {
            Default::default()
        };
        let known_hosts = (row.kind == worker_known_hosts::KIND)
            .then(|| known_hosts_input(&row, &state_of(&row))).transpose()?;
        tx.commit().await?;
        (serde_json::from_str::<Value>(&row.input).map_err(fail)?, outputs, row.kind, known_hosts)
    };
    let mut invalid = false;
    for Dispatch { step, route_input } in sends {
        let step = &step;
        if kind == schedule_enable::KIND {
            invalid |= send_fenced(id, step, FencedPlan::Schedule(&input)).await?;
            continue;
        }
        if let Some(plan) = &known_hosts {
            invalid |= send_fenced(id, step, FencedPlan::KnownHosts(plan)).await?;
            continue;
        }
        if let Some(plan) = route_engine::plan(&kind, &input).filter(|_| step.node_id == 0) {
            let spec = step.spec()?;
            if kind == "route.update" && step.action == "route.cutover" {
                route_cutover(id, step, &plan["route_update"]).await?;
                invalid = true;
                continue;
            }
            if kind == "route.destroy"
                && let Some(at) = crate::route_destroy::wait_until(&spec, &outputs)?
                && now_ms() < at
            {
                gateway_db()?.query("update operation_engine_steps set resend_at_ms = ? where id = ? and sends = ? and status = 'sent'")
                    .bind(at).bind(step.id).bind(step.sends).statement().await?;
                schedule_deadline(id, &step.name, step.sends, at).await?;
                continue;
            }
            schedule_deadline(id, &step.name, step.sends, step.resend_at_ms.unwrap_or_default()).await?;
            let output = route_engine::local_step(&kind, plan, &spec, &outputs).await;
            settle_route_step(step, output).await?;
            invalid = true;
            continue;
        }
        let order = if let Some(route_input) = route_input {
            match route_input {
                Ok(mut input) => {
                    put_content(step.node_id, &mut input).await?;
                    sign(id, step, input)
                }
                Err(error) => Err(error),
            }
        } else {
            rule_input(&input).and_then(|rule| sign(id, step, rule))
        };
        let (wire, nonce, expires) = match order {
            Ok(order) => order,
            Err(e) => {
                tracing::error!(operation = id, error = %e, "order not made");
                let _writer = WRITER.lock().await;
                gateway_db()?.query("update operation_engine_steps set status = 'failed', done_ms = ?, error_code = 'engine.order_invalid' where id = ? and status = 'sent'")
                    .bind(now_ms()).bind(step.id).statement().await?;
                invalid = true;
                continue;
            }
        };
        let published = async {
            schedule_deadline(id, &step.name, step.sends, step.resend_at_ms.unwrap_or_default()).await?;
            ensure_node(step.node_id).await?;
            publish(format!("orbit.node.{}.orders", step.node_id), headers(&[("Nats-Msg-Id", nonce.clone())]), wire.into_bytes()).await
        }
        .await;
        match published {
            Ok(()) => tracing::info!(operation = id, step = %step.name, nonce, expires_ms = expires, sends = step.sends, "order published"),
            Err(e) => {
                let _writer = WRITER.lock().await;
                gateway_db()?.query("update operation_engine_steps set status = 'pending' where id = ? and status = 'sent'").bind(step.id).statement().await?;
                return Err(fail(format!("engine.publish_failed: {} ({e})", step.name)));
            }
        }
    }
    Ok(invalid)
}

/// A durable deadline can reissue an uncertain publish with the same step identity.
enum FencedPlan<'a> {
    Schedule(&'a Value),
    KnownHosts(&'a worker_known_hosts::Input),
}

impl FencedPlan<'_> {
    fn order_input(&self, step: &Step) -> laravel::Result<Value> {
        match self {
            Self::Schedule(input) => schedule_enable::order_input(step, input),
            Self::KnownHosts(input) => input.order_input(step),
        }
    }

    fn permits(&self, expires: i64) -> bool {
        match self {
            Self::Schedule(input) => schedule_enable::future_at(input, expires),
            Self::KnownHosts(input) => expires <= input.deadline(),
        }
    }

    fn hold(&self) -> String {
        match self {
            Self::Schedule(input) => schedule_enable::fence(input["id"].as_str().unwrap_or_default()),
            Self::KnownHosts(input) => input.hold(),
        }
    }
}

async fn send_fenced(id: i64, step: &StepRow, plan: FencedPlan<'_>) -> laravel::Result<bool> {
    let spec = step.spec()?;
    let order = plan.order_input(&spec);
    if matches!(&plan, FencedPlan::KnownHosts(_)) && !plan.permits(now_ms() + EXPIRES_AFTER_MS as i64) {
        return Ok(true); // Advance settles only the steps whose result can safely retire.
    }
    if order.is_err() || !plan.permits(now_ms() + EXPIRES_AFTER_MS as i64) {
        let _writer = WRITER.lock().await;
        let updated = gateway_db()?.query("update operation_engine_steps
            set status=case when first_order_expires_ms is null then 'failed' else status end,
                error_code=case when first_order_expires_ms is null then 'engine.order_invalid' else error_code end,
                done_ms=case when first_order_expires_ms is null then ? else done_ms end, resend_at_ms=null
            where id=? and status='sent' and sends=?")
            .bind(now_ms()).bind(step.id).bind(step.sends).statement().await?;
        return Ok(updated.rows_affected() != 0 && step.first_order_expires_ms.is_none());
    }
    schedule_deadline(id, &step.name, step.sends, step.resend_at_ms.unwrap_or_default()).await?;
    ensure_node(step.node_id).await?;
    let mut order = order?;
    let key = signing_key()?;
    if let FencedPlan::KnownHosts(input) = &plan {
        if worker_known_hosts::sha256(key.verifying_key().as_bytes()) != input.signer() {
            return Err(fail("engine.signer_mismatch"));
        }
        if step.name == worker_known_hosts::WRITE {
            put_content(step.node_id, &mut order).await?;
        }
    }
    let (wire, nonce, expires) = sign_with_key(id, step, order, &key)?;
    {
        let _writer = WRITER.lock().await;
        let mut tx = gateway_db()?.begin().await?;
        claim(&mut tx, id).await?;
        let expires = expires as i64;
        let lock = plan.hold();
        if now_ms() >= expires || !within_replay_window(step.first_order_expires_ms, expires)
            || !plan.permits(expires)
        {
            return Ok(false);
        }
        let claimed = tx.query("update operation_engine_steps set first_order_expires_ms=coalesce(first_order_expires_ms,?), updated_at=?
            where id=? and status='sent' and sends=? and resend_at_ms is not null
            and exists (select 1 from operations where id=? and lock_key=? and status='running'
                and json_extract(state,'$.engine.finished_ms') is null
                and (cancel_requested_at is null or operation_engine_steps.first_order_expires_ms is not null))")
            .bind(expires).bind(now()).bind(step.id).bind(step.sends).bind(id).bind(lock).statement().await?;
        if claimed.rows_affected() == 0 {
            return Ok(false);
        }
        tx.commit().await?;
    }
    publish(format!("orbit.node.{}.orders", step.node_id), headers(&[("Nats-Msg-Id", nonce.clone())]), wire.into_bytes()).await?;
    tracing::info!(operation = id, step = %step.name, nonce, expires_ms = expires, sends = step.sends, "order published");
    Ok(false)
}

async fn route_cutover(id: i64, step: &StepRow, intent: &Value) -> laravel::Result<()> {
    let _writer = WRITER.lock().await;
    let mut tx = gateway_db()?.begin().await?;
    claim(&mut tx, id).await?;
    let Some(row) = operation(&mut tx, id).await? else { return Ok(()) };
    let current = steps(&mut tx,id).await?.into_iter().any(|row| row.id == step.id && row.sends == step.sends && row.status == "sent");
    if !owns(&row) || TERMINAL.contains(&row.status.as_str()) || !current {
        return Ok(());
    }
    if row.cancel_requested_at.is_some() {
        step_update(&mut tx, step.id, "status = 'failed', done_ms = ?, error_code = 'operation.cancelled'", vec![json!(now_ms())]).await?;
    } else {
        let output = crate::route_update::cutover(&mut tx, intent).await?;
        step_update(&mut tx, step.id, "status = 'done', done_ms = ?, output = ?", vec![json!(now_ms()),json!(output)]).await?;
    }
    tx.commit().await?;
    Ok(())
}

async fn settle_route_step(step: &StepRow, result: laravel::Result<Option<String>>) -> laravel::Result<()> {
    let (status, output, error) = match result {
        Ok(output) => ("done", output, None),
        Err(error) => {
            tracing::warn!(step = %step.name, %error, "Route Gateway step refused");
            ("failed", None, Some("route.gateway_step_failed"))
        }
    };
    let _writer = WRITER.lock().await;
    gateway_db()?.query("update operation_engine_steps set status = ?, output = ?, error_code = ?,
                        done_ms = ?, updated_at = ? where id = ? and sends = ? and status = 'sent'")
        .bind(status).bind(output).bind(error).bind(now_ms()).bind(now()).bind(step.id).bind(step.sends)
        .statement().await?;
    Ok(())
}

async fn put_content(node: i64, input: &mut Value) -> laravel::Result<()> {
    let mut pending = vec![input];
    while let Some(value) = pending.pop() {
        if let Some(content) = value["blob"]["content"].as_str() {
            let digest = hex::encode(Sha256::digest(content.as_bytes()));
            publish(format!("$KV.CONTENT.n{node}.{digest}"), Default::default(), content.as_bytes().to_vec()).await?;
            value["blob"] = json!({"sha256":digest});
        } else {
            match value {
                Value::Object(object) => pending.extend(object.values_mut()),
                Value::Array(list) => pending.extend(list.iter_mut()),
                _ => {}
            }
        }
    }
    Ok(())
}

/// FirewallEngineFlow::input: the typed rule the executor's firewall family reads.
fn rule_input(input: &Value) -> laravel::Result<RuleInput> {
    let rule = &input["firewall"]["rule"];
    let text = |v: &Value| v.as_str().map(str::to_owned).ok_or_else(|| fail("firewall intent incomplete"));
    Ok(RuleInput {
        action: text(&rule["action"])?,
        port: text(&rule["port"])?,
        protocol: text(&rule["protocol"])?,
        source: text(&rule["source"])?,
        comment: text(&rule["comment"])?,
        ensure: text(&input["firewall"]["ensure"])?,
        retain: rule["retain"] == json!(true),
        route: None,
        interface_in: None,
        interface_out: None,
        destination: None,
    })
}

/// ExecutorOrderSigner::signStep with the executor's own payload type: `<id>:<step>`, a fresh nonce, an 8 s expiry.
fn sign(id: i64, step: &StepRow, input: impl serde::Serialize) -> laravel::Result<(String, String, u64)> {
    sign_with_key(id, step, input, &signing_key()?)
}

fn sign_with_key(id: i64, step: &StepRow, input: impl serde::Serialize, key: &ed25519_dalek::SigningKey)
    -> laravel::Result<(String, String, u64)>
{
    let mut nonce = [0_u8; 16];
    getrandom::fill(&mut nonce).map_err(fail)?;
    let expires_ms = u64::try_from(now_ms()).map_err(fail)? + EXPIRES_AFTER_MS;
    let payload = Payload {
        action: step.action.clone(),
        node: step.node_id.to_string().parse().map_err(fail)?,
        target: step.target.parse().map_err(fail)?,
        operation: format!("{id}:{}", step.name).parse().map_err(fail)?,
        nonce: Nonce::from_bytes(nonce),
        expires_ms,
        power_check: PowerCheck::Default,
        input,
    };
    let wire = payload.sign(key).map_err(fail)?;
    Ok((wire, payload.nonce.to_string(), expires_ms))
}

/// Signed point read on the Node's authenticated core NATS read subject, separate from ORDERS.
pub(crate) async fn request_file(operation: i64, node: i64, input: Value) -> laravel::Result<Option<Value>> {
    let step = StepRow {
        id: 0, name: "guard-read".into(), node_id: node, action: "file.read".into(), target: node.to_string(),
        after: "[]".into(), status: "sent".into(), sends: 1, budget_ms: 4_000, resend_ms: 4_000,
        first_sent_ms: None, first_order_expires_ms: None, resend_at_ms: None, done_ms: None, output: None, error_code: None,
    };
    let (wire, _, _) = sign(operation, &step, input)?;
    let (client, _) = bus().await?;
    let reply = client.request(format!("orbit.node.{node}.reads"), wire.into()).await.map_err(fail)?;
    let line: Line = serde_json::from_slice(&reply.payload).map_err(fail)?;
    let Line::Ran(ran) = &line else { return Ok(None) };
    if ran.reply.operation.to_string() != format!("{operation}:guard-read")
        || ran.reply.action.to_string() != step.action || ran.reply.target.to_string() != step.target
    {
        return Err(fail("engine.receipt_mismatch"));
    }
    line.to_value().map(Some).map_err(fail)
}

/// Engine::onReceipt: the receipt's Node comes from its subject; its line names `<id>:<step>`.
pub async fn on_receipt(node: i64, line: Line) -> laravel::Result<()> {
    let Some(operation_step) = line.operation().map(str::to_owned) else { return Ok(()) };
    let Some(captures) = STEP_LINE.captures(operation_step.as_bytes()).map_err(fail)? else { return Ok(()) };
    let id: i64 = std::str::from_utf8(&captures[1]).map_err(fail)?.parse().map_err(fail)?;
    let name = std::str::from_utf8(&captures[2]).map_err(fail)?.to_owned();
    {
        let _writer = WRITER.lock().await;
        let db = gateway_db()?;
        let mut tx = db.begin().await?;
        claim(&mut tx, id).await?;
        let Some(row) = operation(&mut tx, id).await? else { return Ok(()) };
        if !owns(&row) {
            return Err(fail("engine.owner_mismatch"));
        }
        // PHP can end a run when its global budget expires. A late line must not settle an
        // open step on that run. Preserve the existing late counter for already settled steps.
        let Some(step) = steps(&mut tx, id).await?.into_iter().find(|s| s.name == name) else { return Ok(()) };
        if TERMINAL.contains(&row.status.as_str()) && !matches!(step.status.as_str(), "done" | "failed") {
            return Ok(());
        }
        if step.node_id != node {
            return Ok(());
        }
        if route_engine::for_kind(&row.kind) {
            let verified = match &line {
                Line::Ran(ran) => Some(&ran.reply),
                Line::Refused(refused) => refused.first.as_ref().and_then(Option::as_ref).map(|ran| &ran.reply),
                _ => None,
            };
            if verified.is_some_and(|reply| reply.action.to_string() != step.action || reply.target.to_string() != step.target)
                || step.first_sent_ms.is_none()
            {
                return Ok(());
            }
        }
        if receipt_bound(&row.kind) {
            let input;
            let plan = if row.kind == worker_known_hosts::KIND {
                input = known_hosts_input(&row, &state_of(&row))?;
                if !input.matches_step(&step.spec()?) {
                    return Ok(());
                }
                Some(&input)
            } else {
                if step.action != schedule_enable::ACTION {
                    return Ok(());
                }
                None
            };
            if step.first_order_expires_ms.is_none()
                || !record_fenced_output(&mut tx, &step, &line, &operation_step, plan).await?
            {
                return Ok(());
            }
        } else {
            record(&mut tx, &step, &line).await?;
        }
        tx.commit().await?;
    }
    crash("crash-after-receipt-commit");
    advance(id, false).await
}

/// Only a matched terminal result can settle a published receipt-bound step.
async fn record_fenced_output(tx: &mut laravel::db::AnyTransaction<'_>, step: &StepRow, line: &Line, operation: &str,
    known_hosts: Option<&worker_known_hosts::Input>,
) -> laravel::Result<bool> {
    let reply = match line {
        Line::Ran(ran) => &ran.reply,
        Line::Refused(refused) if refused.reason == "replayed_nonce" => {
            let Some(Some(first)) = &refused.first else { return Ok(false) };
            &first.reply
        }
        // An unrun attempt does not settle a previously published file write. Only a
        // journal result can discharge that hold, including a stored result returned on replay.
        Line::Unrun(unrun) if known_hosts.is_none() && unrun.operation.as_ref().is_some_and(|id| id.as_str() == operation)
            && unrun.action.is_some_and(|act| act.to_string() == step.action)
            && unrun.target.as_ref().is_some_and(|id| id.to_string() == step.target) => {
            return record_fenced_failure(tx, step, &unrun.code).await;
        }
        _ => return Ok(false),
    };
    if reply.operation.as_str() != operation || reply.action.to_string() != step.action || reply.target.to_string() != step.target {
        return Ok(false);
    }
    let output = match &reply.outcome {
        Outcome::Output { stdout } if known_hosts.map_or_else(|| schedule_enable::evidence(stdout),
            |plan| step.name == worker_known_hosts::VERIFY && plan.evidence(stdout)) => stdout.clone(),
        Outcome::Applied { changes } if known_hosts.is_some() && step.name == worker_known_hosts::WRITE => changes.to_string(),
        Outcome::Failed { code, .. } => return record_fenced_failure(tx, step, code).await,
        _ if known_hosts.is_some() && step.name == worker_known_hosts::WRITE => return Ok(false),
        Outcome::Output { .. } | Outcome::Done | Outcome::Applied { .. } =>
            return record_fenced_failure(tx, step, "engine.receipt_invalid").await,
        _ => return Ok(false),
    };
    if matches!(step.status.as_str(), "done" | "failed") {
        step_update(tx, step.id, "late = late + 1", vec![]).await?;
    } else {
        step_update(tx, step.id, "status='done', done_ms=?, output=?", vec![json!(now_ms()), json!(output)]).await?;
    }
    Ok(true)
}

async fn record_fenced_failure(tx: &mut laravel::db::AnyTransaction<'_>, step: &StepRow, code: &str) -> laravel::Result<bool> {
    if code == orbit_executor_core::executor::ORDER_EXPIRED || code.starts_with("blob.") {
        return Ok(false);
    }
    if matches!(step.status.as_str(), "done" | "failed") {
        step_update(tx, step.id, "late = late + 1", vec![]).await?;
    } else {
        step_update(tx, step.id, "status='failed', done_ms=?, error_code=?",
            vec![json!(now_ms()), json!(bounded_receipt_code(code))]).await?;
    }
    Ok(true)
}

fn bounded_receipt_code(code: &str) -> &str {
    let code = if code.is_empty() { "executor.failed" } else { code };
    &code[..code.floor_char_boundary(128)]
}

/// Engine::record for a run that is not receipt-bound, on the executor's own result line.
async fn record(tx: &mut laravel::db::AnyTransaction<'_>, step: &StepRow, line: &Line) -> laravel::Result<()> {
    if step.status == "done" || step.status == "failed" {
        return step_update(tx, step.id, "late = late + 1", vec![]).await;
    }
    let now = json!(now_ms());
    let expired = orbit_executor_core::executor::ORDER_EXPIRED;
    let failed = |code: &str| {
        let code = if code.is_empty() { "executor.failed" } else { code };
        let code = bounded_receipt_code(code);
        ("status = 'failed', done_ms = ?, error_code = ?", vec![now.clone(), json!(code)])
    };
    let (sets, binds) = match line {
        // A redelivered order's replay carries the first order's result once it exists: that result is the step's.
        Line::Refused(refused) if refused.reason == "replayed_nonce" => match &refused.first {
            Some(Some(first)) => return Box::pin(record(tx, step, &Line::Ran((**first).clone()))).await,
            _ => return Ok(()),
        },
        // The order waited past its expiry, or expired before the executor took its lock: it never acted; send a new one.
        Line::Refused(refused) if refused.reason == "expired" => ("status = 'pending'", vec![]),
        Line::Refused(refused) => failed(&refused.reason),
        Line::Unrun(unrun) if unrun.code == expired => ("status = 'pending'", vec![]),
        Line::Unrun(unrun) => failed(&unrun.code),
        Line::Ran(ran) => match &ran.reply.outcome {
            Outcome::Applied { changes } => ("status = 'done', done_ms = ?, output = ?", vec![now, json!(changes.to_string())]),
            Outcome::Output { stdout } => ("status = 'done', done_ms = ?, output = ?", vec![now, json!(stdout)]),
            Outcome::Failed { code, .. } if code == expired => ("status = 'pending'", vec![]),
            Outcome::Failed { code, .. } | Outcome::Partial { code } => failed(code),
            // `done`, and a sleep's result, which is sent as `done`.
            _ => ("status = 'done', done_ms = ?, output = ?", vec![now, Value::Null]),
        },
        // A line shape this Gateway does not know settles nothing, as PHP's `default => null`.
        _ => return Ok(()),
    };
    step_update(tx, step.id, sets, binds).await
}

/// FirewallEngineFlow::finish, then FirewallIntentProjection::apply: the terminal Operation and its rule, once.
async fn finish(id: i64) -> laravel::Result<()> {
    let _writer = WRITER.lock().await;
    let db = gateway_db()?;
    let mut tx = db.begin().await?;
    claim(&mut tx, id).await?;
    let Some(row) = operation(&mut tx, id).await? else { return Ok(()) };
    if !owns(&row) {
        return Err(fail("engine.owner_mismatch"));
    }
    if TERMINAL.contains(&row.status.as_str()) || row.kind == schedule_enable::KIND {
        // The PHP durable subscriber applies the existing Schedule projection after the worker commits.
        return Ok(());
    }
    let all = steps(&mut tx, id).await?;
    let state = state_of(&row);
    let started = state["engine"]["started_ms"].as_i64().unwrap_or_else(now_ms);
    let finished = state["engine"]["finished_ms"].as_i64().unwrap_or(started);
    let times = (zulu(started), zulu(finished));
    if let Some(failed) = all.iter().find(|s| s.status == "failed") {
        let mapped;
        let (step, code) = if row.kind == "route.update" {
            let input: Value = serde_json::from_str(&row.input).map_err(fail)?;
            mapped = crate::route_update::failure(&mut tx,&input["route_update"], &failed.name, failed.error_code.as_deref().unwrap_or_default()).await?;
            (mapped["failed_step"].as_str().ok_or_else(|| fail("route.failure_missing"))?,
                mapped["error_code"].as_str().ok_or_else(|| fail("route.failure_missing"))?)
        } else if row.kind == "route.destroy" {
            crate::route_destroy::failure(&failed.spec()?)
        } else {
            (failed.name.as_str(), failed.error_code.as_deref().unwrap_or_default())
        };
        terminal(&mut tx, &row, "failed", Some(code), Some(step), &json!({"error_code":code,"failed_step":step}), Some(times)).await?;
    } else if row.cancel_requested_at.is_some() && all.iter().any(|step| step.status != "done") {
        terminal(&mut tx, &row, "cancelled", Some("operation.cancelled"), None, &json!([]), Some(times)).await?;
    } else if row.kind == worker_known_hosts::KIND {
        let result = known_hosts_input(&row, &state)?.result();
        terminal(&mut tx, &row, "succeeded", None, None, &result, Some(times)).await?;
    } else if route_engine::for_kind(&row.kind) {
        let input: Value = serde_json::from_str(&row.input).map_err(fail)?;
        let route = input["route_id"].as_i64().ok_or_else(|| fail("route.target_missing"))?;
        let result = match row.kind.as_str() {
            "route.destroy" => crate::route_destroy::project_success(&mut tx, &input).await?,
            "route.update" => crate::route_update::settle(&mut tx, &input["route_update"]).await?,
            _ => json!({"ready":true, "route_id":route}),
        };
        terminal(&mut tx, &row, "succeeded", None, None, &result, Some(times)).await?;
    } else {
        // FirewallEngineFlow::finish: an absent intent (remove) ends `absent`, any other `active`; zero changes is a skip.
        let absent = serde_json::from_str::<Value>(&row.input).ok().is_some_and(|input| input["firewall"]["ensure"] == "absent");
        let changes: i64 = all.iter().filter_map(|s| s.output.as_deref().and_then(|o| o.parse::<i64>().ok())).sum();
        let mut result = json!({"backend": if absent { "absent" } else { "active" }});
        if changes == 0 {
            result["skipped"] = json!(if absent { "firewall.rule_absent" } else { "firewall.rule_exists" });
        }
        terminal(&mut tx, &row, "succeeded", None, None, &result, Some(times)).await?;
    }
    tx.commit().await?;
    Ok(())
}

/// DirectOperation::record's terminal write and the rule's status (FirewallIntentProjection::apply).
async fn terminal(tx: &mut laravel::db::AnyTransaction<'_>, row: &OpRow, status: &str, code: Option<&str>, failed_step: Option<&str>,
    result: &Value, times: Option<(String, String)>) -> laravel::Result<()> {
    let mut state = state_of(row);
    state["native_failure"] = failed_step.map_or(Value::Null, |step| json!({"failed_step": step, "stderr_recorded": false}));
    let finished_at = times.as_ref().map_or_else(now, |(_, f)| f.replacen('T', " ", 1).chars().take(19).collect());
    change(tx, row.id, true, "status = ?, finished_at = ?, lock_key = null, current_step = null, failed_step = ?, error_code = ?, result = ?, state = ?",
        vec![json!(status), json!(finished_at), json!(failed_step), json!(code), result.clone(), state]).await?;
    let input: Value = serde_json::from_str(&row.input).unwrap_or(Value::Null);
    if route_engine::for_kind(&row.kind) {
        let route = input["route_id"].as_i64().ok_or_else(|| fail("route.target_missing"))?;
        if status == "succeeded" && row.kind == "route.create" {
            tx.query("update routes set status = 'active', sites_published = 1, failed_step = null, error_code = null, updated_at = ? where id = ?")
                .bind(now()).bind(route).statement().await?;
        } else if status == "failed" && row.kind != "route.update" {
            tx.query("update routes set failed_step = ?, error_code = ?, updated_at = ? where id = ?")
                .bind(failed_step).bind(code).bind(now()).bind(route).statement().await?;
        }
        tx.query("delete from route_publication_holds where operation_id = ?").bind(row.id).statement().await?;
        return Ok(());
    }
    // FirewallIntentProjection::apply: a removal that succeeded deletes its record; any other end updates it.
    if let Some(rule) = input["rule_id"].as_i64().filter(|_| row.kind == crate::firewall::Kind::Remove.name() && status == "succeeded") {
        crate::firewall_notices::deleted(tx, rule).await?;
        tx.query("delete from firewall_rules where id = ?").bind(rule).statement().await?;
    } else if let Some(rule) = input["rule_id"].as_i64() {
        tx.query("update firewall_rules set status = ?, failed_step = ?, error_code = ?, updated_at = ? where id = ?")
            .bind(if status == "succeeded" { "active" } else { "failed" })
            .bind(failed_step.map(str::to_owned))
            .bind(code.map(str::to_owned))
            .bind(now())
            .bind(rule)
            .statement()
            .await?;
        if status == "succeeded" {
            crate::firewall_notices::created(tx, rule).await?;
        }
    }
    tracing::info!(operation = row.id, kind = %row.kind, status, code, "operation projected");
    Ok(())
}

/// `engine:consume`: EngineConsumeCommand. Each message is settled as EngineBus::settle does: acknowledged when handled,
/// redelivered after a second when the handler fails, terminated when it cannot be read.
pub async fn consume() -> laravel::Result<()> {
    // The standalone fixture owns its own JetStream. The shared-worker topology gives both
    // durables and the Node auth callout to PHP.
    if std::env::var_os("ORBIT_RUST_ENGINE_SOCKET").is_some() || std::env::var_os("SPIKE_NATS_SEED_FILE").is_some() {
        return Err(fail("engine.php_owns_consumers"));
    }
    setup().await?;
    let (_, js) = bus().await?;
    let receipts = js.get_stream("RECEIPTS").await.map_err(fail)?
        .get_or_create_consumer("gateway-receipts", consumer::push::Config {
            durable_name: Some("gateway-receipts".into()), deliver_subject: RECEIPTS_DELIVER.into(), filter_subject: "orbit.receipts.*".into(),
            ack_policy: consumer::AckPolicy::Explicit, ack_wait: Duration::from_secs(30), max_deliver: -1, ..Default::default()
        })
        .await
        .map_err(fail)?;
    let events = js.get_stream("ENGINE").await.map_err(fail)?
        .get_or_create_consumer("gateway-engine", consumer::push::Config {
            durable_name: Some("gateway-engine".into()), deliver_subject: EVENTS_DELIVER.into(),
            filter_subjects: vec!["orbit.engine.start".into(), "orbit.engine.deadline".into()],
            ack_policy: consumer::AckPolicy::Explicit, ack_wait: Duration::from_secs(30), max_deliver: -1,
            deliver_policy: consumer::DeliverPolicy::New, ..Default::default()
        })
        .await
        .map_err(fail)?;
    let mut receipts = receipts.messages().await.map_err(fail)?;
    let mut events = events.messages().await.map_err(fail)?;
    let every = std::env::var("SPIKE_RECONCILE_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(2_000);
    let mut reconcile = tokio::time::interval(Duration::from_millis(every));
    tracing::info!("engine:consume ready");
    loop {
        tokio::select! {
            _ = reconcile.tick() => {
                if let Err(e) = reconcile_runs().await {
                    tracing::error!(error = %e, "reconcile failed");
                }
            }
            Some(message) = receipts.next() => {
                let message = message.map_err(fail)?;
                let handled = handle_receipt(&message).await;
                settle(&message, handled).await;
            }
            Some(message) = events.next() => {
                let message = message.map_err(fail)?;
                let handled = handle_event(&message).await;
                settle(&message, handled).await;
            }
            _ = tokio::signal::ctrl_c() => return Ok(()),
        }
    }
}

/// The reconciler (PHP: Engine::nudgeIfStalled), from the persisted intent alone. A run that is stalled longer than
/// SPIKE_STALL_MS (default 3 s) gets the event that moves it on: a queued run whose start event was lost or never sent gets
/// its start event again (`start-<id>`); a running run gets a deadline (`nudge-<id>-<step state>-<sends>`), which resends an
/// overdue or pending step, or projects an ended run. Message ids make concurrent reconcilers publish each event once within
/// the duplicate window; past it, the transition's compare-and-set makes a second event change nothing.
pub async fn reconcile_runs() -> laravel::Result<()> {
    #[derive(laravel::db::FromRow)]
    struct Open {
        id: i64,
        status: String,
        state: Option<String>,
        step_status: Option<String>,
        sends: Option<i64>,
        resend_at_ms: Option<i64>,
    }
    let stall: i64 = std::env::var("SPIKE_STALL_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(3_000);
    let open = gateway_db()?
        .query("select o.id, o.status, o.state, s.status as step_status, s.sends, s.resend_at_ms from operations o
                left join operation_engine_steps s on s.operation_id = o.id and s.name = ?
                where o.kind in (?, ?, ?) and o.status in ('queued', 'running') and json_extract(o.state, '$.engine.owner') = 'rust'
                  and json_extract(o.state, '$.swamp_run_id') = 'engine-' || o.id")
        .bind(STEP)
        .bind(crate::firewall::Kind::Allow.name())
        .bind(crate::firewall::Kind::Deny.name())
        .bind(crate::firewall::Kind::Remove.name())
        .select_as::<Open>()
        .await?;
    let now = now_ms();
    let mut events = Vec::new();
    for run in open {
        let state: Value = run.state.as_deref().and_then(|s| serde_json::from_str(s).ok()).unwrap_or(Value::Null);
        let started = state["engine"]["started_ms"].as_i64().or_else(|| state["engine"]["admitted_ms"].as_i64()).unwrap_or(now);
        let stalled = Stalled { id: run.id, status: &run.status, step: run.step_status.as_deref(), sends: run.sends.unwrap_or_default(),
            resend_at_ms: run.resend_at_ms, started_ms: started, ended: !state["engine"]["finished_ms"].is_null() };
        if let Some((subject, msg_id)) = stalled.event(now, stall) {
            events.push((run.id, subject, msg_id));
        }
    }
    barrier();
    for (id, subject, msg_id) in events {
        tracing::warn!(operation = id, subject, msg_id, "reconcile: stalled run");
        publish(subject.into(), headers(&[("Nats-Msg-Id", msg_id)]), json!({"operation": id}).to_string().into_bytes()).await?;
    }
    Ok(())
}

/// A probe's rendezvous (SPIKE_RECONCILE_BARRIER=<dir>): after reading the runs, mark this pass ready and wait, at most 20 s,
/// for the harness's `go`, so concurrent passes all read before any publishes.
fn barrier() {
    let Ok(dir) = std::env::var("SPIKE_RECONCILE_BARRIER") else { return };
    let dir = std::path::Path::new(&dir);
    let _ = std::fs::write(dir.join(format!("ready-{}", std::process::id())), b"");
    let until = std::time::Instant::now() + Duration::from_secs(20);
    while !dir.join("go").exists() && std::time::Instant::now() < until {
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// One open run as the reconciler reads it.
struct Stalled<'a> {
    id: i64,
    status: &'a str,
    step: Option<&'a str>,
    sends: i64,
    resend_at_ms: Option<i64>,
    started_ms: i64,
    ended: bool,
}

impl Stalled<'_> {
    /// The event that moves a run stalled past `stall` ms on, with the message id that makes concurrent reconcilers publish it
    /// once, or none while it is moving.
    fn event(&self, now: i64, stall: i64) -> Option<(&'static str, String)> {
        let (id, sends) = (self.id, self.sends);
        let late = now - self.started_ms > stall;
        match (self.status, self.step) {
            _ if self.ended => Some(("orbit.engine.deadline", format!("nudge-{id}-end"))),
            ("queued", Some("pending")) if late => Some(("orbit.engine.start", format!("start-{id}"))),
            ("running", Some("pending")) if late => Some(("orbit.engine.deadline", format!("nudge-{id}-pending-{sends}"))),
            ("running", Some("sent")) if now > self.resend_at_ms.unwrap_or(i64::MAX).saturating_add(stall) => {
                Some(("orbit.engine.deadline", format!("nudge-{id}-sent-{sends}")))
            }
            ("running", Some("done" | "failed")) if late => Some(("orbit.engine.deadline", format!("nudge-{id}-ended-{sends}"))),
            _ => None,
        }
    }
}

/// `bus:publish`: a probe that publishes stdin to a subject on JetStream with a message id, as a duplicate receipt or event.
pub async fn publish_raw(subject: String, msg_id: String, body: Vec<u8>) -> laravel::Result<()> {
    publish(subject, headers(&[("Nats-Msg-Id", msg_id)]), body).await
}

enum Handled {
    Done,
    Malformed(String),
    Failed(String),
}

async fn settle(message: &jetstream::Message, handled: Handled) {
    let kind = match handled {
        Handled::Done => jetstream::AckKind::Ack,
        Handled::Malformed(why) => {
            tracing::error!(subject = %message.subject, why, "message terminated");
            jetstream::AckKind::Term
        }
        Handled::Failed(why) => {
            tracing::error!(subject = %message.subject, why, "message redelivered");
            jetstream::AckKind::Nak(Some(Duration::from_secs(1)))
        }
    };
    if let Err(e) = message.ack_with(kind).await {
        tracing::error!(error = %e, "settle failed");
    }
}

/// EngineBus::receipt: the Node from `orbit.receipts.<node>`, the body as the executor's [`Receipt`].
async fn handle_receipt(message: &jetstream::Message) -> Handled {
    let subject = message.subject.as_str();
    let Some(node) = subject.strip_prefix("orbit.receipts.").filter(|n| {
        (1..=10).contains(&n.len()) && n.as_bytes()[0] != b'0' && n.bytes().all(|b| b.is_ascii_digit())
    }) else {
        return Handled::Malformed("engine.receipt_subject_invalid".into());
    };
    let Ok(receipt) = serde_json::from_slice::<Receipt>(&message.payload) else {
        return Handled::Malformed("engine.receipt_invalid".into());
    };
    tracing::info!(subject, line = %String::from_utf8_lossy(&message.payload), "receipt");
    match on_receipt(node.parse().unwrap_or_default(), receipt.line).await {
        Ok(()) => Handled::Done,
        Err(e) => Handled::Failed(e.to_string()),
    }
}

async fn handle_event(message: &jetstream::Message) -> Handled {
    let Ok(event) = serde_json::from_slice::<Value>(&message.payload) else { return Handled::Malformed("engine.message_invalid".into()) };
    let Some(id) = event["operation"].as_i64().filter(|id| *id > 0) else { return Handled::Done };
    let deadline = message.subject.as_str() == "orbit.engine.deadline";
    tracing::info!(subject = %message.subject, operation = id, "engine event");
    match advance(id, deadline).await {
        Ok(()) => Handled::Done,
        Err(e) => Handled::Failed(e.to_string()),
    }
}

/// `bus:tap`: a probe that prints every order, receipt and engine event published on the bus as one JSON line, with an order's
/// signed payload decoded. A plain subscriber: it takes nothing from the streams.
pub async fn tap() -> laravel::Result<()> {
    use base64::Engine as _;
    let (client, js) = bus().await?;
    let mut all = futures_util::stream::select_all([
        client.subscribe("orbit.node.*.orders").await.map_err(fail)?,
        client.subscribe("orbit.receipts.*").await.map_err(fail)?,
        client.subscribe("orbit.engine.>").await.map_err(fail)?,
    ]);
    // What the ENGINE stream stored: a message schedule's deadline is appended by the server, which a plain subscriber does not
    // see, and a deduplicated republish is not stored twice. A read-only ordered consumer reads the stored messages.
    let deadlines = loop {
        match js.get_stream("ENGINE").await {
            Ok(stream) => break stream,
            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    };
    let mut deadlines = deadlines
        .create_consumer(consumer::push::OrderedConfig {
            deliver_subject: client.new_inbox(),
            filter_subjects: vec!["orbit.engine.start".into(), "orbit.engine.deadline".into()],
            deliver_policy: consumer::DeliverPolicy::All,
            ..Default::default()
        })
        .await
        .map_err(fail)?
        .messages()
        .await
        .map_err(fail)?;
    loop {
        tokio::select! {
            Some(message) = all.next() => {
                let id = message.headers.as_ref().and_then(|h| h.get("Nats-Msg-Id")).map(|v| v.as_str().to_owned());
                let body = String::from_utf8_lossy(&message.payload).into_owned();
                let decoded = if message.subject.ends_with(".orders") {
                    body.split('.').next().and_then(|p| base64::engine::general_purpose::STANDARD.decode(p).ok())
                        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok()).map_or(Value::Null, |payload| json!({"payload": payload}))
                } else {
                    serde_json::from_str::<Value>(&body).unwrap_or(Value::Null)
                };
                println!("{}", json!({"at_ms": now_ms(), "via": "core", "subject": message.subject.as_str(), "msg_id": id, "body": decoded}));
            }
            Some(message) = deadlines.next() => {
                let message = message.map_err(fail)?;
                let sequence = message.info().map(|info| info.stream_sequence).ok();
                let body = serde_json::from_slice::<Value>(&message.payload).unwrap_or(Value::Null);
                println!("{}", json!({"at_ms": now_ms(), "via": "jetstream", "subject": message.subject.as_str(), "stream_seq": sequence, "body": body}));
            }
            else => return Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{OpRow, Stalled, owns, reserve_ready_steps, steps};
    use laravel::config::database::{ConnectionConfig, Database};
    use laravel::db::DatabaseManager;
    use serde_json::json;

    #[test]
    fn only_a_marked_firewall_operation_bound_to_its_own_run_can_advance() {
        let mut row = OpRow { id: 8, kind: "firewall.allow".into(), operation_version: 1, node_id: Some(2),
            target_id: 2, target_type: "node".into(), lock_key: None, input: "{}".into(), state: None,
            status: "running".into(), current_step: None, cancel_requested_at: None };
        assert!(!owns(&row));
        row.state = Some(json!({"swamp_run_id": "engine-8", "engine":{"started_ms":1}}).to_string());
        assert!(!owns(&row), "legacy PHP run");
        row.state = Some(json!({"swamp_run_id":"engine-18","engine":{"owner":"rust"}}).to_string());
        assert!(!owns(&row), "another run");
        row.state = Some(json!({"swamp_run_id":"engine-8","engine":{"owner":"rust"}}).to_string());
        for kind in ["firewall.allow", "firewall.deny", "firewall.remove"] {
            row.kind = kind.into();
            assert!(owns(&row));
        }
        row.kind = "process.start".into();
        assert!(!owns(&row), "unported kind");
    }

    #[tokio::test]
    async fn route_unlink_reserves_an_order_only_for_a_symlink() -> laravel::Result<()> {
        // A regular Caddyfile skips the unlink. A symlink still requires a host order.
        for (file_type, needed) in [("file", false), ("symlink", true)] {
            let db = DatabaseManager::new(&Database::default(), ".")
                .connect(ConnectionConfig::new("sqlite::memory:"))?;
            let mut tx = db.begin().await?;
            tx.query("create table operation_engine_steps (id integer primary key, operation_id integer,
                name text, node_id integer, action text, target text, after text, status text, sends integer,
                budget_ms integer, resend_ms integer, first_sent_ms integer, first_order_expires_ms integer, resend_at_ms integer,
                done_ms integer, output text, error_code text, updated_at text)").statement().await?;
            for (name, action, after, status, sends, output) in [
                ("site-2-read-caddy", "file.read", json!([]), "done", 1, Some(json!({"state":"present", "type":file_type}).to_string())),
                ("site-2-unlink-caddy", "file.ensure", json!(["site-2-read-caddy"]), "pending", 0, None),
                ("final-2-read-caddy", "file.read", json!(["site-2-unlink-caddy"]), "pending", 0, None),
            ] {
                tx.query("insert into operation_engine_steps (operation_id, name, node_id, action, target, after, status,
                    sends, budget_ms, resend_ms, output) values (8, ?, 2, ?, '2', ?, ?, ?, 30000, 10000, ?)")
                    .bind(name).bind(action).bind(after.to_string()).bind(status).bind(sends).bind(output).statement().await?;
            }
            let op = OpRow { id: 8, kind: "route.update".into(), operation_version: 1, node_id: Some(2),
                target_id: 2, target_type: "route".into(), lock_key: None, input: json!({"route_update":{"plan":{"retire_nodes":[2]}}}).to_string(),
                state: None, status: "running".into(), current_step: None, cancel_requested_at: None };
            let dispatches = reserve_ready_steps(&mut tx, &op, false, 1_000).await?;
            let rows = steps(&mut tx, op.id).await?;
            assert_eq!(dispatches.len(), 1);
            if needed {
                assert_eq!(dispatches[0].step.name, "site-2-unlink-caddy");
                assert_eq!(dispatches[0].route_input.as_ref().unwrap().as_ref().unwrap()["state"], "absent");
                assert_eq!((rows[1].status.as_str(), rows[1].sends, rows[1].first_sent_ms), ("sent", 1, Some(1_000)));
                assert_eq!(rows[2].status, "pending");
            } else {
                assert_eq!(dispatches[0].step.name, "final-2-read-caddy");
                assert_eq!((rows[1].status.as_str(), rows[1].sends, rows[1].first_sent_ms), ("done", 0, None));
                assert_eq!(rows[1].output.as_deref(), Some("not needed"));
            }
        }
        Ok(())
    }

    fn run(status: &'static str, step: &'static str, sends: i64, resend_at_ms: Option<i64>, ended: bool) -> Stalled<'static> {
        Stalled { id: 9, status, step: Some(step), sends, resend_at_ms, started_ms: 1_000, ended }
    }

    #[test]
    fn a_stalled_run_gets_the_event_that_moves_it_and_a_moving_run_none() {
        // A queued run whose start event was lost: its start event again, under the admission's own message id.
        assert_eq!(run("queued", "pending", 0, None, false).event(5_000, 3_000), Some(("orbit.engine.start", "start-9".into())));
        assert_eq!(run("queued", "pending", 0, None, false).event(3_000, 3_000), None, "not stalled yet");
        // A sent step past its resend time and the grace: a deadline, once per send.
        assert_eq!(run("running", "sent", 1, Some(11_000), false).event(14_001, 3_000), Some(("orbit.engine.deadline", "nudge-9-sent-1".into())));
        assert_eq!(run("running", "sent", 1, Some(11_000), false).event(13_000, 3_000), None, "its own deadline may still come");
        // A recorded result whose run did not end, and an ended run whose projection did not land.
        assert_eq!(run("running", "done", 1, Some(11_000), false).event(5_000, 3_000), Some(("orbit.engine.deadline", "nudge-9-ended-1".into())));
        assert_eq!(run("running", "done", 1, Some(11_000), true).event(5_000, 3_000), Some(("orbit.engine.deadline", "nudge-9-end".into())));
        assert_eq!(run("running", "pending", 2, None, false).event(5_000, 3_000), Some(("orbit.engine.deadline", "nudge-9-pending-2".into())));
    }
}
