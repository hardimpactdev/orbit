//! The executor on NATS `JetStream` (ADR 0271): it pulls this Node's orders from its durable consumer, checks each one
//! exactly as the socket does, reads the content the order names, runs it, publishes the receipt, and acknowledges the
//! order only after `JetStream` stored the receipt. An order that is never acknowledged comes back after the consumer's
//! acknowledgement wait, and the journal answers it as a repeat. While an order runs, the bus sends progress
//! acknowledgements, so a short wait never redelivers a step that still runs. The order signature stays the boundary: a
//! NATS server cannot forge an order.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_nats::jetstream::{self, AckKind};
use futures_util::StreamExt as _;
use orbit_executor_core::executor::{Executor, Run};
use orbit_executor_core::server::{self, Log, Settings};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};

/// The bus's settings, written by the converge. Without the file the executor serves its socket alone.
pub const CONFIG_PATH: &str = "/etc/orbit/executor/nats.json";
/// Content read from the `CONTENT` bucket, by SHA-256. Root only: content may hold a secret, such as an env file.
pub const BLOBS_PATH: &str = "/var/lib/orbit/executor/blobs";
const PROGRESS_EVERY: Duration = Duration::from_secs(2);
const RECONNECT_AFTER: Duration = Duration::from_secs(1);
const CONSUMER_WAIT: Duration = Duration::from_secs(5);
/// The capability report is refreshed this often; the Gateway's `NODES` bucket forgets a report after five minutes, so a
/// stopped executor stops receiving kinds.
const REPORT_EVERY: Duration = Duration::from_secs(60);

/// The Node holds no bus credential: the Gateway's auth callout admits the connection by its `WireGuard` address and gives
/// it a short-lived user with only this Node's subjects.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    /// `nats://<gateway>:4222`, over `WireGuard`.
    url: String,
}

/// Orders running at once: two per CPU, between 2 and 8. In an Incus container the CPU quota sits on the host side and the
/// affinity mask can name more CPUs than the container may use; lxcfs shows the real count in `/proc/cpuinfo`, so the
/// smaller of the two counts.
fn slots() -> usize {
    let affinity = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
    let listed = std::fs::read_to_string("/proc/cpuinfo")
        .map_or(affinity, |text| text.lines().filter(|line| line.starts_with("processor")).count());
    affinity.min(listed.max(1)).saturating_mul(2).clamp(2, 8)
}

/// Starts the bus in its own thread when the Node has a bus configuration; it reconnects after every failure.
pub fn start<R: Run + 'static>(settings: Arc<Settings>, executor: Arc<Executor<R>>, log: Log) {
    let text = match std::fs::read_to_string(CONFIG_PATH) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
        Err(error) => return log(&format!("{CONFIG_PATH}: {error}")),
    };
    let config: Config = match serde_json::from_str(&text) {
        Ok(config) => config,
        Err(error) => return log(&format!("{CONFIG_PATH} is not valid: {error}")),
    };
    let spawned = std::thread::Builder::new().name("nats-bus".to_owned()).spawn(move || {
        let runtime = match tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build() {
            Ok(runtime) => runtime,
            Err(error) => return log(&format!("nats bus runtime failed: {error}")),
        };
        runtime.block_on(async move {
            loop {
                if let Err(error) = consume(&config, &settings, &executor, log).await {
                    log(&format!("nats bus ended: {error}"));
                }
                tokio::time::sleep(RECONNECT_AFTER).await;
            }
        });
    });
    if let Err(error) = spawned {
        log(&format!("nats bus thread failed: {error}"));
    }
}

async fn consume<R: Run + 'static>(
    config: &Config,
    settings: &Arc<Settings>,
    executor: &Arc<Executor<R>>,
    log: Log,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let node = settings.node.as_str().to_owned();
    // The Node's NATS user may subscribe only to its own inbox prefix, so it never sees another Node's replies.
    let client = async_nats::ConnectOptions::new()
        .custom_inbox_prefix(format!("_INBOX.node-{node}"))
        .connect(config.url.as_str())
        .await?;
    let context = jetstream::new(client.clone());
    // The report comes first, and it keeps coming while the bus waits: the Gateway starts a kind on the state machine only
    // for a Node with a fresh report, and makes the Node's consumer with its first order. Until then the consumer is
    // missing, and the bus waits for it quietly.
    report_actions(&context, settings, &node).await?;
    let reporter = tokio::spawn({
        let (context, settings, node) = (context.clone(), Arc::clone(settings), node.clone());
        async move {
            let mut every = tokio::time::interval(REPORT_EVERY);
            every.tick().await;
            loop {
                every.tick().await;
                if let Err(error) = report_actions(&context, &settings, &node).await {
                    log(&format!("capability report failed: {error}"));
                }
            }
        }
    });
    let reads = tokio::spawn(answer_reads(job_for(&client, &context, &node), Arc::clone(settings), Arc::clone(executor), log));
    let result = serve(&context, client, &node, settings, executor, log).await;
    reporter.abort();
    reads.abort();
    result
}

fn job_for(client: &async_nats::Client, context: &jetstream::Context, node: &str) -> Job {
    Job { client: client.clone(), context: context.clone(), node: node.to_owned() }
}

/// Answers signed read orders on core NATS request/reply, `orbit.node.<node>.reads` (docs/reference/executor.md#signed-reads):
/// a read changes nothing, so it needs no stream, no receipt and no acknowledgement. Only a read that stays outside the journal
/// is answered here ([`orbit_executor_core::action::Action::outside_journal`]); any other order is refused, so a change, and a
/// read that journals its first answer, always takes the durable order stream.
async fn answer_reads<R: Run + 'static>(job: Job, settings: Arc<Settings>, executor: Arc<Executor<R>>, log: Log) {
    if !orbit_executor_core::action::Action::ALL.iter().copied().any(|action| action.read_only() && settings.enabled.allows(action)) {
        return;
    }
    let mut requests = match job.client.subscribe(format!("orbit.node.{}.reads", job.node)).await {
        Ok(requests) => requests,
        Err(error) => return log(&format!("read subscription failed: {error}")),
    };
    while let Some(request) = requests.next().await {
        let (job, settings, executor) = (job.clone(), Arc::clone(&settings), Arc::clone(&executor));
        tokio::spawn(async move {
            let Some(reply) = request.reply.clone() else { return };
            let line = job.read(&request.payload, &settings, &executor, log).await;
            if let Err(error) = job.client.publish(reply, line.to_string().into()).await {
                log(&format!("read reply failed: {error}"));
            }
        });
    }
}

/// Waits for the Node's consumer, then pulls its orders.
async fn serve<R: Run + 'static>(
    context: &jetstream::Context,
    client: async_nats::Client,
    node: &str,
    settings: &Arc<Settings>,
    executor: &Arc<Executor<R>>,
    log: Log,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let mut waited = false;
    let consumer: jetstream::consumer::PullConsumer = loop {
        match context.get_consumer_from_stream(format!("node-{node}"), "ORDERS").await {
            Ok(consumer) => break consumer,
            Err(error) if consumer_missing(&error) => {
                if !waited {
                    log(&format!("nats bus waits for consumer node-{node}: {error}"));
                    waited = true;
                }
                tokio::time::sleep(CONSUMER_WAIT).await;
            }
            Err(error) => return Err(error.into()),
        }
    };
    let width = slots();
    log(&format!("nats bus joined as node-{node} with {width} slots"));
    let job = job_for(&client, context, node);
    pull(&consumer, &job, width, settings, executor, log).await
}

/// Pulls orders while a slot is free: an order is taken only when it can start, so a busy Node never lets a pulled order
/// wait past its acknowledgement wait.
async fn pull<R: Run + 'static>(
    consumer: &jetstream::consumer::PullConsumer,
    job: &Job,
    width: usize,
    settings: &Arc<Settings>,
    executor: &Arc<Executor<R>>,
    log: Log,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let permits = Arc::new(tokio::sync::Semaphore::new(width));
    // One message per pull: at most one order waits in the client for a free slot.
    let mut messages = consumer.stream().max_messages_per_batch(1).messages().await?;
    loop {
        let permit = Arc::clone(&permits).acquire_owned().await?;
        let Some(message) = messages.next().await else { break };
        let message = message?;
        let job = job.clone();
        let (settings, executor) = (Arc::clone(settings), Arc::clone(executor));
        tokio::spawn(async move {
            job.handle(message, &settings, &executor, log).await;
            drop(permit);
        });
    }
    Ok(())
}

/// The Node's consumer does not exist yet: the Gateway has sent this Node no order so far.
fn consumer_missing(error: &jetstream::stream::ConsumerError) -> bool {
    matches!(error.kind(), jetstream::stream::ConsumerErrorKind::JetStream(inner)
        if inner.error_code() == jetstream::ErrorCode::CONSUMER_NOT_FOUND)
}

/// Whether the kernel's clock follows a time source, as chrony or timesyncd set it; None when the kernel cannot say. A
/// read-only `adjtimex`: it changes nothing. Signed orders expire seconds after the Gateway signs them, so the Gateway's
/// Doctor warns about a Node whose clock drifts unsynchronized.
fn clock_synchronized() -> Option<bool> {
    // SAFETY: `timex` is a plain C struct of integers, for which all zero bytes are a valid value.
    let mut timex: libc::timex = unsafe { std::mem::zeroed() };
    // SAFETY: `modes` is 0, so adjtimex only reads the kernel's clock state into the struct, which is a valid, exclusive
    // reference for the call.
    let state = unsafe { libc::adjtimex(&mut timex) };
    if state < 0 {
        return None;
    }
    Some(state != libc::TIME_ERROR && timex.status & libc::STA_UNSYNC == 0)
}

/// One family's optional inputs, each under the wire name of the action that takes it.
type Features = fn() -> &'static [(&'static str, &'static [&'static str])];

/// Each family's optional inputs, which its own crate registers, in the report's order. Git registers two blocks with
/// docker's between them, so the report stays byte-identical to the one that listed them inline; a later version-bumped
/// change may merge the git blocks.
const FEATURES: [Features; 9] = [
    orbit_executor_instance::features,
    orbit_executor_power::features,
    orbit_executor_route::features,
    orbit_executor_firewall::features,
    orbit_executor_host::features,
    orbit_executor_git::worktree_features,
    orbit_executor_docker::features,
    orbit_executor_git::history_features,
    orbit_executor_incus::features,
];

/// Builds the capability report stored in KV `NODES`: enabled actions, which of them accept `<node>:<part>` targets,
/// the optional inputs its actions take (`features`), version, and kernel clock synchronization state.
fn capability_report(settings: &Settings) -> serde_json::Value {
    let actions: Vec<&str> = orbit_executor_core::action::Action::ALL
        .iter()
        .copied()
        .filter(|action| settings.enabled.allows(*action))
        .map(orbit_executor_core::action::Action::name)
        .collect();
    let node_targets: Vec<&str> = orbit_executor_core::action::Action::ALL
        .iter()
        .copied()
        .filter(|action| {
            settings.enabled.allows(*action)
                && action.target_kind() == orbit_executor_core::action::TargetKind::Node
        })
        .map(orbit_executor_core::action::Action::name)
        .collect();
    // An older executor refuses an input it does not know, so the Gateway sends one only to a Node that names it here.
    let features: Vec<&str> = FEATURES
        .iter()
        .flat_map(|family| family())
        .filter(|(action, _)| action.parse().is_ok_and(|action| settings.enabled.allows(action)))
        .flat_map(|(_, features)| features.iter().copied())
        .collect();
    serde_json::json!({
        "actions": actions,
        "node_targets": node_targets,
        "features": features,
        "version": env!("CARGO_PKG_VERSION"),
        "clock_synchronized": clock_synchronized(),
    })
}

/// Tells the Gateway which primitives this Node runs: every action whose family the Node's roles enable, in KV `NODES` under
/// `n<node>`, with its clock's state. The Gateway starts a kind on the state machine only when every Node it touches reported
/// its primitives.
async fn report_actions(
    context: &jetstream::Context,
    settings: &Settings,
    node: &str,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let body = capability_report(settings).to_string();
    context.publish(format!("$KV.NODES.n{node}"), body.into()).await?.await?;
    Ok(())
}

/// What one order needs from the bus.
#[derive(Clone)]
struct Job {
    client: async_nats::Client,
    context: jetstream::Context,
    node: String,
}

impl Job {
    async fn handle<R: Run + 'static>(&self, message: jetstream::Message, settings: &Arc<Settings>, executor: &Arc<Executor<R>>, log: Log) {
        let now = server::now_ms();
        let wire = message.payload.to_vec();
        // The check may ask Incus whether the target exists: it runs on a blocking thread.
        let checked = tokio::task::spawn_blocking({
            let (wire, settings, executor) = (wire.clone(), Arc::clone(settings), Arc::clone(executor));
            move || server::verify(&wire, &settings, &executor, now, log, "nats")
        })
        .await
        .unwrap_or_else(|_| Err(serde_json::json!({"status": "refused", "reason": "executor.panicked", "node_clock_ms": now})));
        let (line, dedup) = match checked {
            Err(refused) => (with_unverified_identity(refused, &wire), format!("refused-{}", short_digest(&wire))),
            Ok(verified) => {
                let dedup = verified.nonce().to_string();
                if let Err(code) = self.fetch_blobs(verified.action(), verified.input()).await {
                    log(&format!("content of {} unavailable: {code}", verified.operation()));
                    let line = serde_json::json!({"status": "failed", "code": code, "operation": verified.operation(),
                        "action": verified.action(), "target": verified.target(), "node_clock_ms": now});
                    (line, dedup)
                } else {
                    let line = self.run(&message, executor, verified, now, log).await;
                    // Only the order's own result uses the nonce as its message id. A refusal, such as the replay of a
                    // redelivered order, must never take that id, or JetStream would drop the real result as a duplicate.
                    let dedup = if line["status"] == "refused" { format!("refused-{dedup}") } else { dedup };
                    (line, dedup)
                }
            }
        };
        if self.publish_receipt(&line, &dedup).await {
            if let Err(error) = message.ack().await {
                log(&format!("order ack failed: {error}"));
            }
        } else {
            log("receipt not stored; the order comes back and the journal answers it");
        }
    }

    /// One signed read: checked as every order is, its content read, then run on a blocking thread. The line is the reply.
    async fn read<R: Run + 'static>(&self, wire: &[u8], settings: &Arc<Settings>, executor: &Arc<Executor<R>>, log: Log) -> serde_json::Value {
        let now = server::now_ms();
        let wire = wire.to_vec();
        let checked = tokio::task::spawn_blocking({
            let (wire, settings, executor) = (wire.clone(), Arc::clone(settings), Arc::clone(executor));
            move || server::verify(&wire, &settings, &executor, now, log, "nats-read")
        })
        .await
        .unwrap_or_else(|_| Err(serde_json::json!({"status": "refused", "reason": "executor.panicked", "node_clock_ms": now})));
        let verified = match checked {
            Ok(verified) if verified.action().outside_journal(verified.input()) => verified,
            Ok(_) => return serde_json::json!({"status": "refused", "reason": "executor.not_a_read", "node_clock_ms": now}),
            Err(refused) => return with_unverified_identity(refused, &wire),
        };
        // The content is read within the order's life: the Gateway takes no reply after it, and the read itself stops by then too.
        let left = verified.expires_ms().saturating_sub(server::now_ms());
        let fetched = tokio::time::timeout(Duration::from_millis(left), self.fetch_blobs(verified.action(), verified.input())).await;
        let failed = match fetched {
            Ok(Ok(())) => None,
            Ok(Err(code)) => Some(code),
            Err(_) => Some(orbit_executor_core::executor::ORDER_EXPIRED),
        };
        if let Some(code) = failed {
            return serde_json::json!({"status": "failed", "code": code, "operation": verified.operation(), "action": verified.action(),
                "target": verified.target(), "node_clock_ms": now});
        }
        let executor = Arc::clone(executor);
        tokio::task::spawn_blocking(move || server::run_line(&executor, &verified, server::now_ms(), log, "nats-read"))
            .await
            .unwrap_or_else(|_| serde_json::json!({"status": "failed", "code": "executor.panicked", "node_clock_ms": now}))
    }

    /// Runs the order on a blocking thread and sends progress acknowledgements until it ends.
    async fn run<R: Run + 'static>(
        &self,
        message: &jetstream::Message,
        executor: &Arc<Executor<R>>,
        verified: orbit_executor_core::order::VerifiedOrder,
        now: u64,
        log: Log,
    ) -> serde_json::Value {
        let executor = Arc::clone(executor);
        let mut work = tokio::task::spawn_blocking(move || server::run_line(&executor, &verified, now, log, "nats"));
        let mut progress = tokio::time::interval(PROGRESS_EVERY);
        progress.tick().await;
        loop {
            tokio::select! {
                done = &mut work => {
                    return done.unwrap_or_else(|_| serde_json::json!({"status": "failed", "code": "executor.panicked", "node_clock_ms": now}));
                }
                _ = progress.tick() => {
                    if let Err(error) = message.ack_with(AckKind::Progress).await {
                        log(&format!("progress ack failed: {error}"));
                    }
                }
            }
        }
    }

    /// Publishes the receipt to `orbit.receipts.<node>` and waits until `JetStream` stored it.
    async fn publish_receipt(&self, line: &serde_json::Value, dedup: &str) -> bool {
        let body = serde_json::json!({"node": self.node, "line": line}).to_string();
        let mut headers = async_nats::HeaderMap::new();
        headers.insert("Nats-Msg-Id", dedup);
        match self.context.publish_with_headers(format!("orbit.receipts.{}", self.node), headers, body.into()).await {
            Ok(ack) => ack.await.is_ok(),
            Err(_) => false,
        }
    }

    /// Reads every blob the order names (`{"blob": {"sha256": …}}` anywhere in its input) from the `CONTENT` bucket into the
    /// local cache, by a direct get of this Node's own key, and checks its hash. A cached blob is not read again.
    async fn fetch_blobs(&self, action: orbit_executor_core::action::Action, input: &serde_json::Value) -> Result<(), &'static str> {
        if !prefetched(action, input) {
            return Ok(());
        }
        let mut digests = Vec::new();
        collect_blobs(input, &mut digests);
        for digest in digests {
            if !valid_digest(&digest) {
                return Err("blob.input_invalid");
            }
            let path = blob_path(&digest);
            if path.exists() {
                continue;
            }
            let reply = self
                .client
                .request(format!("$JS.API.DIRECT.GET.KV_CONTENT.$KV.CONTENT.n{}.{digest}", self.node), "".into())
                .await
                .map_err(|_| "blob.fetch_failed")?;
            if reply.status.is_some_and(|status| status != async_nats::StatusCode::OK) {
                return Err("blob.missing");
            }
            if hex_digest(&reply.payload) != digest {
                return Err("blob.hash_mismatch");
            }
            let payload = reply.payload.clone();
            tokio::task::spawn_blocking(move || store_blob(&path, &payload))
                .await
                .map_err(|_| "blob.cache_failed")?
                .map_err(|_| "blob.cache_failed")?;
        }
        Ok(())
    }
}

/// A refusal before verification carries the unverified Operation, action and target when the payload decodes, so the
/// Gateway can route it. The Gateway treats it as a refusal only; nothing acts on it.
fn with_unverified_identity(mut line: serde_json::Value, wire: &[u8]) -> serde_json::Value {
    use base64::Engine as _;
    let payload = std::str::from_utf8(wire)
        .ok()
        .and_then(|text| text.split('.').next())
        .and_then(|encoded| base64::engine::general_purpose::STANDARD.decode(encoded).ok())
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
    if let Some(payload) = payload {
        for field in ["operation", "action", "target"] {
            if let Some(value) = payload.get(field) {
                line[field] = value.clone();
            }
        }
    }
    line
}

/// Whether the executor fetches an order's blobs before it runs. A `git.history.read` whose `count_set` or `reached` query
/// has a shape the read refuses fetches none, so the read refuses it `git.input_invalid` whatever the cache or the store
/// holds. A `file.read` takes no blob, so it fetches none and its `content` refuses `host.input_invalid` alike. Every other
/// order fetches as before.
fn prefetched(action: orbit_executor_core::action::Action, input: &serde_json::Value) -> bool {
    use orbit_executor_core::action::Action;
    action != Action::FileRead && (action != Action::GitHistoryRead || !orbit_executor_git::history_shape_refused(input))
}

fn collect_blobs(value: &serde_json::Value, digests: &mut Vec<String>) {
    match value {
        serde_json::Value::Object(map) => {
            if let Some(digest) = map.get("blob").and_then(|blob| blob.get("sha256")).and_then(serde_json::Value::as_str) {
                digests.push(digest.to_owned());
            }
            map.values().for_each(|inner| collect_blobs(inner, digests));
        }
        serde_json::Value::Array(items) => items.iter().for_each(|inner| collect_blobs(inner, digests)),
        _ => {}
    }
}

/// A lowercase SHA-256 in hex.
#[must_use]
pub fn valid_digest(digest: &str) -> bool {
    digest.len() == 64 && digest.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The lowercase hex SHA-256 of some bytes.
#[must_use]
pub fn hex_digest(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().fold(String::with_capacity(64), |mut hex, byte| {
        // Writing to a String cannot fail.
        let _ = write!(hex, "{byte:02x}");
        hex
    })
}

fn short_digest(bytes: &[u8]) -> String {
    hex_digest(bytes).chars().take(32).collect()
}

/// Where a blob with this digest is cached.
#[must_use]
pub fn blob_path(digest: &str) -> PathBuf {
    Path::new(BLOBS_PATH).join(digest)
}

/// Reads a cached blob and checks its digest again, so a primitive never uses bytes that changed on disk.
///
/// # Errors
///
/// `blob.input_invalid`, `blob.missing` or `blob.hash_mismatch`.
pub fn read_blob(digest: &str) -> Result<Vec<u8>, &'static str> {
    if !valid_digest(digest) {
        return Err("blob.input_invalid");
    }
    let bytes = std::fs::read(blob_path(digest)).map_err(|_| "blob.missing")?;
    if hex_digest(&bytes) != digest {
        return Err("blob.hash_mismatch");
    }
    Ok(bytes)
}

fn store_blob(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(BLOBS_PATH)?;
    std::fs::set_permissions(BLOBS_PATH, std::fs::Permissions::from_mode(0o700))?;
    let partial = path.with_extension("part");
    std::fs::write(&partial, bytes)?;
    std::fs::rename(&partial, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `capability_report` as main 64b612105a wrote it, every family's features inline: the reference for the ORB-6551 refactor.
    #[expect(clippy::too_many_lines, reason = "main's function, kept whole as the reference")]
    fn main_report(settings: &Settings) -> serde_json::Value {
        let actions: Vec<&str> = orbit_executor_core::action::Action::ALL
            .iter()
            .copied()
            .filter(|action| settings.enabled.allows(*action))
            .map(orbit_executor_core::action::Action::name)
            .collect();
        let node_targets: Vec<&str> = orbit_executor_core::action::Action::ALL
            .iter()
            .copied()
            .filter(|action| {
                settings.enabled.allows(*action)
                    && action.target_kind() == orbit_executor_core::action::TargetKind::Node
            })
            .map(orbit_executor_core::action::Action::name)
            .collect();
        // An older executor refuses an input it does not know, so the Gateway sends one only to a Node that names it here.
        let mut features: Vec<&str> = Vec::new();
        if settings.enabled.allows(orbit_executor_core::action::Action::InstanceT3) {
            features.extend(["instance.t3_pairing", "instance.fetch_seed"]);
        }
        // `discard` is fenced, and takes `legacy: true`: the legacy power helper's discard runs first.
        if settings.enabled.allows(orbit_executor_core::action::Action::Discard) {
            features.extend(["discard.fenced", "discard.legacy"]);
        }
        // `tls.ensure_csr` takes its folder's owner and modes and the request's subject from the Gateway (ADR 0271 N3).
        if settings.enabled.allows(orbit_executor_core::action::Action::TlsEnsureCsr) {
            features.push("tls.csr_input");
        }
        // `ufw.ensure_rule` takes a rule's tuple, owned by its exact comment, and is receipt-fenced.
        let ufw = settings.enabled.allows(orbit_executor_core::action::Action::UfwEnsureRule);
        features.extend(ufw.then_some(["ufw.ensure_rule_tuple", "ufw.ensure_rule_fenced"]).into_iter().flatten());
        // `posix.acl.ensure` takes `scope: tree`, one entry over one folder tree (docs/reference/executor.md#primitives).
        if settings.enabled.allows(orbit_executor_core::action::Action::PosixAclEnsure) {
            features.push("posix.acl.tree");
        }
        // `posix.acl.ensure` takes the tree options `mask`, `owner` and `walk` and answers the typed skip counts.
        if settings.enabled.allows(orbit_executor_core::action::Action::PosixAclEnsure) {
            features.push("posix.acl.tree_options");
        }
        // `posix.acl.ensure` takes `hard_links: change`: the tree walk changes a plain file of more than one name, as `setfacl -R`.
        if settings.enabled.allows(orbit_executor_core::action::Action::PosixAclEnsure) {
            features.push("posix.acl.tree_hard_links");
        }
        // `systemd.unit.ensure` takes `strict` and its fields `report` and `final_stop`, and an absent `state` with it. A strict
        // order runs the process family's calls, each with its own limit (`strict_parity`), which an executor without it does not.
        if settings.enabled.allows(orbit_executor_core::action::Action::SystemdUnitEnsure) {
            features.extend(["systemd.unit.strict", "systemd.unit.strict_parity"]);
        }
        // `systemd.unit.restart` takes `parity` and its fields `enabled`, `expect_invocation`, `call_ms`, `polls` and `poll_ms`: the
        // unit branch of `process.restart`, once per order with its journaled note.
        if settings.enabled.allows(orbit_executor_core::action::Action::SystemdUnitRestart) {
            features.push("systemd.unit.restart_parity");
        }
        // `systemd.unit.read` takes `replay: "first"`: the journal answers its first answer to every later delivery of its order.
        if settings.enabled.allows(orbit_executor_core::action::Action::SystemdUnitRead) {
            features.push("systemd.unit.read_replay");
        }
        // `file.read` takes `content: {offset, length}`: one range of a plain file's bytes, beside the whole file's digest.
        if settings.enabled.allows(orbit_executor_core::action::Action::FileRead) {
            features.push("file.read_content");
        }
        // `git.worktree.read` takes `renames`: a staged rename reads as one path, as `git status --porcelain=v1` lists it. And
        // `counts_only`: `HEAD`, its branch, the top folder and the counts, with no path or other branch named. And
        // `lossy_names`, `untracked_except`, `heads_bound` and `stashes_except`: names as U+FFFD, untracked paths left out,
        // bounded branch and stash lists, and stash entries left out.
        if settings.enabled.allows(orbit_executor_core::action::Action::GitWorktreeRead) {
            features.extend([
                "git.worktree.renames",
                "git.worktree.counts_only",
                "git.worktree.lossy_names",
                "git.worktree.untracked_except",
                "git.worktree.heads_bound",
                "git.worktree.stashes_except",
            ]);
        }
        // `docker.container.ensure` takes `parity` and its `image`: the container branch of `process.ensure_state`.
        if settings.enabled.allows(orbit_executor_core::action::Action::DockerContainerEnsure) {
            features.push("docker.container.parity");
        }
        // `docker.container.restart` takes `parity` and its `image`, `expect` and `restart_seconds`: the container branch of
        // `process.restart`.
        if settings.enabled.allows(orbit_executor_core::action::Action::DockerContainerRestart) {
            features.push("docker.container.restart_parity");
        }
        // `docker.container.read` takes `replay: "first"`, as `systemd.unit.read` does.
        if settings.enabled.allows(orbit_executor_core::action::Action::DockerContainerRead) {
            features.push("docker.container.read_replay");
        }
        // `git.history.read` takes the queries `ref`, `common_paths`, `count_set` and `reached`.
        if settings.enabled.allows(orbit_executor_core::action::Action::GitHistoryRead) {
            features.extend([
                "git.history.ref",
                "git.history.common_paths",
                "git.history.count_set",
                "git.history.reached",
            ]);
        }
        // `git.fetch` takes a bundle source without `into`: it imports the ref's objects and writes no ref.
        if settings.enabled.allows(orbit_executor_core::action::Action::GitFetch) {
            features.push("git.fetch.objects_only");
        }
        // The incus writes are receipt-fenced: an expiry before the target lock settles nothing, and the answer goes back only
        // after its `done` record.
        if settings.enabled.allows(orbit_executor_core::action::Action::IncusAclEnsure) {
            features.push("incus.acl.ensure_fenced");
        }
        if settings.enabled.allows(orbit_executor_core::action::Action::IncusDeviceEnsure) {
            features.push("incus.device.ensure_fenced");
        }
        if settings.enabled.allows(orbit_executor_core::action::Action::IncusVolumeEnsure) {
            features.push("incus.volume.ensure_fenced");
        }
        // `incus.instance.read` takes `expanded: true`: the type, `ephemeral` and the expanded disk devices.
        if settings.enabled.allows(orbit_executor_core::action::Action::IncusInstanceRead) {
            features.push("incus.instance.read_expanded");
        }
        // `incus.instance.ensure` `stopped` with `force` also stops a `Frozen` instance.
        if settings.enabled.allows(orbit_executor_core::action::Action::IncusInstanceEnsure) {
            features.push("incus.instance.stop_frozen");
        }
        // `incus.volume.ensure` takes `with_snapshots` on `absent`: the delete takes the volume's snapshots and backups with it.
        if settings.enabled.allows(orbit_executor_core::action::Action::IncusVolumeEnsure) {
            features.push("incus.volume.absent_snapshots");
        }
        serde_json::json!({
            "actions": actions,
            "node_targets": node_targets,
            "features": features,
            "version": env!("CARGO_PKG_VERSION"),
            "clock_synchronized": clock_synchronized(),
        })
    }

    #[test]
    fn every_registered_feature_is_under_an_action_of_the_executor() {
        for (action, features) in FEATURES.iter().flat_map(|family| family()) {
            assert!(action.parse::<orbit_executor_core::action::Action>().is_ok(), "{action} is no action; its features {features:?} would never be reported");
        }
    }

    #[test]
    fn the_capability_report_is_byte_identical_to_main_for_every_set_of_families() {
        use orbit_executor_core::action::Enabled;
        use orbit_executor_core::caller::Policy;
        use orbit_executor_core::order::PinnedKeys;

        let families = ["proof", "power", "firewall", "route", "dns", "instance", "process", "host", "git", "incus", "docker"];
        for set in 0..1_u32 << families.len() {
            let enabled = families.iter().enumerate().filter(|(index, _)| set & 1 << index != 0).map(|(_, family)| *family).collect::<Vec<_>>().join("\n");
            let settings = Settings {
                policy: Policy::production(None, PathBuf::from("/usr/local/bin/orbit-agent")),
                keys: PinnedKeys::parse("11qYAYKxCrfVS/7TyWQHOg7hcvPapiMlrwIaaPcHURo=").expect("valid key"),
                enabled: Enabled::parse(&enabled).expect("families"),
                node: "7".parse().expect("node"),
            };
            assert_eq!(capability_report(&settings).to_string(), main_report(&settings).to_string(), "families {enabled:?}");
        }
    }

    #[test]
    fn blobs_are_found_anywhere_in_an_input() {
        let input = serde_json::json!({"files": [{"blob": {"sha256": "a"}}, {"nested": {"blob": {"sha256": "b"}}}], "blob": {"sha256": "c"}});
        let mut digests = Vec::new();
        collect_blobs(&input, &mut digests);
        digests.sort();
        assert_eq!(digests, ["a", "b", "c"]);
    }

    #[test]
    fn a_history_read_whose_set_list_has_a_refused_shape_fetches_no_blob() {
        use orbit_executor_core::action::Action;
        let d = hex_digest(b"orbit");
        let id = "a".repeat(40);
        let shapes = [
            serde_json::json!({"blob": {"sha256": d}, "extra": 1}),
            serde_json::json!({"blob": {"sha256": d, "size": 1}}),
            serde_json::json!([id, {"blob": {"sha256": d}}]),
            serde_json::json!({"blob": {"sha256": d.to_uppercase()}}),
        ];
        for shape in &shapes {
            for query in [
                serde_json::json!({"count_set": {"tips": shape, "not_remotes": true, "ignore_missing": true}}),
                serde_json::json!({"count_set": {"tips": [id], "not": shape, "not_remotes": true, "ignore_missing": true}}),
                serde_json::json!({"count_set": {"tips": [id], "not_remotes": true, "ignore_missing": true, "minus": shape}}),
                serde_json::json!({"reached": {"commits": shape, "from": [id]}}),
                serde_json::json!({"reached": {"commits": [id], "from": shape}}),
                serde_json::json!({"reached": {"commits": [id], "from": [id], "not": shape}}),
            ] {
                let input = serde_json::json!({"repository": "/srv/r", "budget_ms": 100, "queries": [query]});
                assert!(!prefetched(Action::GitHistoryRead, &input), "{input}");
                // Every other action fetches as before.
                assert!(prefetched(Action::FileEnsure, &input), "{input}");
            }
            // So does an older query of the same action.
            let older = serde_json::json!({"repository": "/srv/r", "budget_ms": 100, "queries": [
                {"common_paths": {"to": id, "base": id, "against": shape, "names": 0}},
            ]});
            assert!(prefetched(Action::GitHistoryRead, &older), "{older}");
        }
        let valid = serde_json::json!({"blob": {"sha256": d}});
        let input = serde_json::json!({"repository": "/srv/r", "budget_ms": 100, "queries": [
            {"count_set": {"tips": valid, "not": valid, "not_remotes": true, "ignore_missing": true, "minus": valid}},
            {"reached": {"commits": valid, "from": valid, "not": valid}},
        ]});
        assert!(prefetched(Action::GitHistoryRead, &input));
    }

    #[tokio::test]
    async fn a_signed_file_read_with_a_blob_in_its_content_refuses_host_input_invalid_and_fetches_nothing() {
        use base64::Engine as _;
        use ed25519_dalek::Signer as _;
        use orbit_executor_core::action::{Action, Enabled};
        use orbit_executor_core::caller::Policy;
        use orbit_executor_core::order::PinnedKeys;
        // The real read handler, `Job::read`, on a client whose server never answers: a blob fetch could only fail or time
        // out, never answer `host.input_invalid`, and an uncached digest stays uncached.
        let client = async_nats::ConnectOptions::new().retry_on_initial_connect().connect("nats://127.0.0.1:1").await.expect("client");
        let job = job_for(&client, &jetstream::new(client.clone()), "7");
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("Caddyfile");
        std::fs::write(&path, b"example.test {\n}\n").expect("write");
        let key = ed25519_dalek::SigningKey::from_bytes(&[3; 32]);
        let settings = Arc::new(Settings {
            policy: Policy::production(None, PathBuf::from("/usr/local/bin/orbit-agent")),
            keys: PinnedKeys::parse(&base64::engine::general_purpose::STANDARD.encode(key.verifying_key().as_bytes())).expect("key"),
            enabled: Enabled::parse("host").expect("families"),
            node: "7".parse().expect("node"),
        });
        let families = crate::Families(orbit_executor_power::Power::new(orbit_executor_power::MIN_THREADS).expect("power"));
        let executor = Arc::new(Executor::start(&dir.path().join("journal"), families, server::now_ms, |_| {}).expect("start").0);
        let uncached = hex_digest(b"file.read content: a digest no Node has cached");
        assert!(!blob_path(&uncached).exists(), "the digest starts uncached");
        let shapes = [
            serde_json::json!([{"blob": {"sha256": "bad"}}, 1]),
            serde_json::json!([{"blob": {"sha256": uncached}}, 1]),
            serde_json::json!({"blob": {"sha256": "bad"}}),
            serde_json::json!({"blob": {"sha256": uncached}}),
            serde_json::json!({"offset": 0, "length": 32_769, "blob": {"sha256": "bad"}}),
            serde_json::json!({"offset": 0, "length": 32_769, "blob": {"sha256": uncached}}),
            serde_json::json!({"offset": 0, "length": 1, "blob": {"sha256": uncached}}),
        ];
        for (nonce, content) in shapes.iter().enumerate() {
            let input = serde_json::json!({"path": path.to_str().expect("utf-8"), "content": content});
            assert!(!prefetched(Action::FileRead, &input), "{input}");
            let payload = serde_json::json!({"action": "file.read", "node": "7", "target": "7", "operation": "read:7",
                "nonce": format!("{:032x}", nonce + 1), "expires_ms": server::now_ms() + 4_000, "input": input});
            let bytes = serde_json::to_vec(&payload).expect("json");
            let engine = base64::engine::general_purpose::STANDARD;
            let wire = format!("{}.{}", engine.encode(&bytes), engine.encode(key.sign(&bytes).to_bytes()));
            let line = job.read(wire.as_bytes(), &settings, &executor, |_| {}).await;
            assert_eq!((line["status"].as_str(), line["code"].as_str()), (Some("failed"), Some("host.input_invalid")), "{content}: {line}");
            assert!(!blob_path(&uncached).exists(), "{content}: nothing is written to the cache");
        }
        // Another read that names blobs still fetches them.
        assert!(prefetched(Action::InstanceWorkRead, &serde_json::json!({"state": {"blob": {"sha256": uncached}}})));
    }

    #[test]
    fn a_digest_is_lowercase_hex_of_sixty_four_characters() {
        assert!(valid_digest(&hex_digest(b"orbit")));
        assert!(!valid_digest(&hex_digest(b"orbit").to_uppercase()));
        assert!(!valid_digest("../../etc/passwd"));
    }

    #[test]
    fn an_unverified_refusal_names_the_operation_for_routing() {
        use base64::Engine as _;
        let payload = base64::engine::general_purpose::STANDARD.encode(br#"{"operation":"41:allow-0","action":"ufw.ensure_rule","target":"3"}"#);
        let line = with_unverified_identity(serde_json::json!({"status": "refused", "reason": "expired"}), format!("{payload}.sig").as_bytes());
        assert_eq!(line["operation"], "41:allow-0");
        assert_eq!(line["target"], "3");
        assert_eq!(line["status"], "refused");
    }

    #[test]
    fn slots_stay_between_two_and_eight() {
        assert!((2..=8).contains(&slots()));
    }

    #[test]
    fn capability_report_lists_club_key_as_a_node_target_action() {
        use orbit_executor_core::action::Enabled;
        use orbit_executor_core::caller::Policy;
        use orbit_executor_core::order::PinnedKeys;

        // RFC 8032 test vector 1 public key (32 bytes, base64).
        let pinned = PinnedKeys::parse("11qYAYKxCrfVS/7TyWQHOg7hcvPapiMlrwIaaPcHURo=").expect("valid key");
        let settings = Settings {
            policy: Policy::production(None, PathBuf::from("/usr/local/bin/orbit-agent")),
            keys: pinned,
            enabled: Enabled::parse("instance").expect("instance family"),
            node: "7".parse().expect("node"),
        };
        let report = capability_report(&settings);
        let node_targets: Vec<&str> = report["node_targets"]
            .as_array()
            .expect("node_targets array")
            .iter()
            .filter_map(serde_json::Value::as_str)
            .collect();
        assert!(node_targets.contains(&"instance.club_key"));
        assert!(!node_targets.contains(&"instance.checkout"));
        assert_eq!(report["features"], serde_json::json!(["instance.t3_pairing", "instance.fetch_seed"]));
    }

    #[test]
    fn capability_report_lists_the_ufw_rule_tuple_and_its_fence_and_the_rule_list_with_the_firewall_family() {
        use orbit_executor_core::action::Enabled;
        use orbit_executor_core::caller::Policy;
        use orbit_executor_core::order::PinnedKeys;

        let settings = |families: &str| Settings {
            policy: Policy::production(None, PathBuf::from("/usr/local/bin/orbit-agent")),
            keys: PinnedKeys::parse("11qYAYKxCrfVS/7TyWQHOg7hcvPapiMlrwIaaPcHURo=").expect("valid key"),
            enabled: Enabled::parse(families).expect("families"),
            node: "7".parse().expect("node"),
        };
        let report = capability_report(&settings("firewall"));
        assert_eq!(report["features"], serde_json::json!(["ufw.ensure_rule_tuple", "ufw.ensure_rule_fenced"]));
        assert_eq!(report["actions"], serde_json::json!(["ufw.ensure_rule", "ufw.rule.list"]));
        assert_eq!(capability_report(&settings("host"))["actions"].as_array().expect("actions").iter().filter(|action| action.as_str().is_some_and(|name| name.starts_with("ufw."))).count(), 0);
    }

    #[test]
    fn capability_report_lists_guarded_dns_records_with_the_dns_family() {
        use orbit_executor_core::action::Enabled;
        use orbit_executor_core::caller::Policy;
        use orbit_executor_core::order::PinnedKeys;

        let settings = Settings {
            policy: Policy::production(None, PathBuf::from("/usr/local/bin/orbit-agent")),
            keys: PinnedKeys::parse("11qYAYKxCrfVS/7TyWQHOg7hcvPapiMlrwIaaPcHURo=").expect("valid key"),
            enabled: Enabled::parse("dns\nroute").expect("dns and route families"),
            node: "7".parse().expect("node"),
        };
        let report = capability_report(&settings);
        assert_eq!(report["features"], serde_json::json!(["tls.csr_input"]));
        assert!(report["actions"].as_array().expect("actions").contains(&serde_json::json!("tls.ensure_csr")));
    }

    #[test]
    fn capability_report_lists_the_acl_tree_scope_its_options_its_hard_links_strict_units_and_file_content_with_the_host_family() {
        use orbit_executor_core::action::Enabled;
        use orbit_executor_core::caller::Policy;
        use orbit_executor_core::order::PinnedKeys;

        let settings = |families: &str| Settings {
            policy: Policy::production(None, PathBuf::from("/usr/local/bin/orbit-agent")),
            keys: PinnedKeys::parse("11qYAYKxCrfVS/7TyWQHOg7hcvPapiMlrwIaaPcHURo=").expect("valid key"),
            enabled: Enabled::parse(families).expect("families"),
            node: "7".parse().expect("node"),
        };
        assert_eq!(capability_report(&settings("host"))["features"], serde_json::json!(["posix.acl.tree", "posix.acl.tree_options", "posix.acl.tree_hard_links", "systemd.unit.strict", "systemd.unit.strict_parity", "systemd.unit.restart_parity", "systemd.unit.read_replay", "file.read_content"]));
        assert_eq!(capability_report(&settings("power"))["features"], serde_json::json!(["discard.fenced", "discard.legacy"]));
        assert_eq!(capability_report(&settings("docker"))["features"], serde_json::json!(["docker.container.parity", "docker.container.restart_parity", "docker.container.read_replay"]));
        // The systemd restart parity and the git features are separate blocks: a Node with both families reports both.
        assert_eq!(
            capability_report(&settings("host\ngit"))["features"],
            serde_json::json!(["posix.acl.tree", "posix.acl.tree_options", "posix.acl.tree_hard_links", "systemd.unit.strict", "systemd.unit.strict_parity", "systemd.unit.restart_parity", "systemd.unit.read_replay", "file.read_content", "git.worktree.renames", "git.worktree.counts_only", "git.worktree.lossy_names", "git.worktree.untracked_except", "git.worktree.heads_bound", "git.worktree.stashes_except", "git.history.ref", "git.history.common_paths", "git.history.count_set", "git.history.reached", "git.fetch.objects_only"])
        );
    }

    #[test]
    fn capability_report_lists_the_worktree_options_the_history_queries_and_objects_only_fetch_with_the_git_family() {
        use orbit_executor_core::action::Enabled;
        use orbit_executor_core::caller::Policy;
        use orbit_executor_core::order::PinnedKeys;

        let settings = |families: &str| Settings {
            policy: Policy::production(None, PathBuf::from("/usr/local/bin/orbit-agent")),
            keys: PinnedKeys::parse("11qYAYKxCrfVS/7TyWQHOg7hcvPapiMlrwIaaPcHURo=").expect("valid key"),
            enabled: Enabled::parse(families).expect("families"),
            node: "7".parse().expect("node"),
        };
        assert_eq!(
            capability_report(&settings("git"))["features"],
            serde_json::json!(["git.worktree.renames", "git.worktree.counts_only", "git.worktree.lossy_names", "git.worktree.untracked_except", "git.worktree.heads_bound", "git.worktree.stashes_except", "git.history.ref", "git.history.common_paths", "git.history.count_set", "git.history.reached", "git.fetch.objects_only"])
        );
        let without = capability_report(&settings("host\ndocker"));
        for feature in ["git.worktree.renames", "git.worktree.counts_only", "git.worktree.lossy_names", "git.worktree.untracked_except", "git.worktree.heads_bound", "git.worktree.stashes_except", "git.history.ref", "git.history.common_paths", "git.history.count_set", "git.history.reached", "git.fetch.objects_only"] {
            assert!(!without["features"].as_array().expect("features").contains(&serde_json::json!(feature)));
        }
        // The docker and git families report both sets, each beside the other.
        assert_eq!(
            capability_report(&settings("git\ndocker"))["features"],
            serde_json::json!([
                "git.worktree.renames",
                "git.worktree.counts_only",
                "git.worktree.lossy_names",
                "git.worktree.untracked_except",
                "git.worktree.heads_bound",
                "git.worktree.stashes_except",
                "docker.container.parity",
                "docker.container.restart_parity",
                "docker.container.read_replay",
                "git.history.ref",
                "git.history.common_paths",
                "git.history.count_set",
                "git.history.reached",
                "git.fetch.objects_only"
            ])
        );
        // Every family at once reports every family's features, each block beside the others.
        assert_eq!(
            capability_report(&settings("proof\npower\nfirewall\nroute\ndns\ninstance\nprocess\nhost\ngit\nincus\ndocker"))["features"],
            serde_json::json!([
                "instance.t3_pairing",
                "instance.fetch_seed",
                "discard.fenced",
                "discard.legacy",
                "tls.csr_input",
                "ufw.ensure_rule_tuple",
                "ufw.ensure_rule_fenced",
                "posix.acl.tree",
                "posix.acl.tree_options",
                "posix.acl.tree_hard_links",
                "systemd.unit.strict",
                "systemd.unit.strict_parity",
                "systemd.unit.restart_parity",
                "systemd.unit.read_replay",
                "file.read_content",
                "git.worktree.renames",
                "git.worktree.counts_only",
                "git.worktree.lossy_names",
                "git.worktree.untracked_except",
                "git.worktree.heads_bound",
                "git.worktree.stashes_except",
                "docker.container.parity",
                "docker.container.restart_parity",
                "docker.container.read_replay",
                "git.history.ref",
                "git.history.common_paths",
                "git.history.count_set",
                "git.history.reached",
                "git.fetch.objects_only",
                "incus.acl.ensure_fenced",
                "incus.device.ensure_fenced",
                "incus.volume.ensure_fenced",
                "incus.instance.read_expanded",
                "incus.instance.stop_frozen",
                "incus.volume.absent_snapshots"
            ])
        );
    }

    #[test]
    fn capability_report_lists_the_fenced_incus_writes_the_expanded_read_and_the_frozen_stop_with_the_incus_family() {
        use orbit_executor_core::action::Enabled;
        use orbit_executor_core::caller::Policy;
        use orbit_executor_core::order::PinnedKeys;

        let settings = |families: &str| Settings {
            policy: Policy::production(None, PathBuf::from("/usr/local/bin/orbit-agent")),
            keys: PinnedKeys::parse("11qYAYKxCrfVS/7TyWQHOg7hcvPapiMlrwIaaPcHURo=").expect("valid key"),
            enabled: Enabled::parse(families).expect("families"),
            node: "7".parse().expect("node"),
        };
        let incus = ["incus.acl.ensure_fenced", "incus.device.ensure_fenced", "incus.volume.ensure_fenced", "incus.instance.read_expanded", "incus.instance.stop_frozen"];
        let mut reported = incus.to_vec();
        reported.push("incus.volume.absent_snapshots");
        assert_eq!(capability_report(&settings("incus"))["features"], serde_json::json!(reported));
        let without = capability_report(&settings("host
git
docker
instance
power"));
        for feature in incus {
            assert!(!without["features"].as_array().expect("features").contains(&serde_json::json!(feature)), "{feature}");
        }
    }

    #[test]
    fn capability_report_lists_the_absent_snapshots_option_and_the_volume_list_with_the_incus_family() {
        use orbit_executor_core::action::Enabled;
        use orbit_executor_core::caller::Policy;
        use orbit_executor_core::order::PinnedKeys;

        let settings = |families: &str| Settings {
            policy: Policy::production(None, PathBuf::from("/usr/local/bin/orbit-agent")),
            keys: PinnedKeys::parse("11qYAYKxCrfVS/7TyWQHOg7hcvPapiMlrwIaaPcHURo=").expect("valid key"),
            enabled: Enabled::parse(families).expect("families"),
            node: "7".parse().expect("node"),
        };
        let incus = capability_report(&settings("incus"));
        assert!(incus["features"].as_array().expect("features").contains(&serde_json::json!("incus.volume.absent_snapshots")));
        assert!(incus["actions"].as_array().expect("actions").contains(&serde_json::json!("incus.volume.list")));
        assert!(incus["node_targets"].as_array().expect("node_targets").contains(&serde_json::json!("incus.volume.list")));
        let without = capability_report(&settings("host
git"));
        assert!(!without["actions"].as_array().expect("actions").contains(&serde_json::json!("incus.volume.list")));
        assert!(!without["features"].as_array().expect("features").contains(&serde_json::json!("incus.volume.absent_snapshots")));
    }
}
