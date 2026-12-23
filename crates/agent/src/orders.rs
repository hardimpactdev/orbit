//! Shared JetStream order consumer and delivery pipeline for the Linux and macOS agents.
//!
//! Pulls orders on demand (acquiring a concurrency slot and waiting until the agent accepts orders
//! before fetching each message), validates and claims each order, answers it through
//! [`crate::journal`], stores its durable receipt, and settles the JetStream delivery through
//! [`orbit_proto::jetstream::settle`]. Platform-specific execution, progress streaming, self-update
//! swap draining (Linux), and `node.remove` teardown attach via [`OrderHandler`].

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use async_nats::jetstream;
use orbit_proto::jetstream::{
    Acknowledge, ConsumerPull, PullBackoff, PullSource, Verdict, publish_stored,
    pull_on_demand_with_backoff, receipt_headers, settle,
};
use orbit_proto::seal::SealKey;
use orbit_proto::{
    ActionError, ActionRequest, ActionResult, Order, Receipt, action, stream, subject,
};

use crate::journal::{Answered, Journal, Recall, answer};

/// How long the agent waits before looking for its durable consumer again; the Gateway creates it.
const CONSUMER_WAIT: Duration = Duration::from_secs(2);
/// Orders running concurrently per node.
pub const ORDER_SLOTS: usize = stream::ORDER_SLOTS;
/// Redelivery delay when JetStream should retry an order whose journal entry or receipt failed.
pub const RETRY_AFTER: Duration = Duration::from_secs(5);
/// Redelivery delay for an order that arrived while the agent was draining to restart itself.
pub const DRAIN_REDELIVERY: Duration = Duration::from_secs(5);
/// Delay between receipt or acknowledgement retries for actions that request multiple tries.
pub const RETRY_WAIT: Duration = Duration::from_secs(1);

/// Redacts `Err` output and the named command-output fields in `Ok` results
/// ([`orbit_redact::COMMAND_OUTPUT_FIELDS`]) with [`orbit_redact::redact_credentials`] before they
/// enter the journal or receipts stream. Data results stay intact and keep their own redaction
/// rules (for example, `database.read` redacts only its connection password plus `redact_text`).
pub(crate) fn finalize(
    id: uuid::Uuid,
    kind: &str,
    result: Result<serde_json::Value, ActionError>,
) -> ActionResult {
    match result {
        Ok(mut output) => {
            orbit_redact::redact_command_output(kind, &mut output);
            ActionResult::success(id, output)
        }
        // One place for every action: a failed step's output can carry a secret, and the error reaches the Gateway.
        Err(error) => ActionResult::failure(
            id,
            error.map_message(|text| orbit_redact::redact_credentials(&text)),
        ),
    }
}

/// Why an order cannot start right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimBusy {
    /// Another task in this agent is already running this order.
    Running,
    /// The agent is draining to restart itself and refuses new orders.
    #[cfg_attr(
        all(not(target_os = "linux"), not(test)),
        expect(
            dead_code,
            reason = "only the Linux agent drains orders before a self-update swap"
        )
    )]
    Draining,
}

/// Whether `order` succeeded at `node.remove` and the agent should stop itself once the receipt
/// landed.
pub fn should_stop_self(kind: &str, result: &ActionResult) -> bool {
    kind == action::NODE_REMOVE && result.ok
}

/// One JetStream delivery of an order. [`jetstream::Message`] implements it; tests use a stand-in.
pub trait OrderDelivery: Acknowledge + Send + Sync {
    fn payload(&self) -> &[u8];
}

impl OrderDelivery for jetstream::Message {
    fn payload(&self) -> &[u8] {
        &self.payload
    }
}

/// Stores a finished order's receipt durably (JetStream in production, a recording stub in tests).
pub trait ReceiptSink: Send + Sync {
    fn publish_receipt(&self, receipt: &Receipt, fresh: bool) -> impl Future<Output = bool> + Send;
}

/// Publishes receipts onto `<prefix>.agent.<node>.receipts` in JetStream.
#[derive(Clone)]
pub struct JetStreamReceipts {
    js: jetstream::Context,
    prefix: String,
    node: String,
}

impl JetStreamReceipts {
    pub fn new(js: jetstream::Context, prefix: String, node: String) -> Self {
        Self { js, prefix, node }
    }
}

impl ReceiptSink for JetStreamReceipts {
    async fn publish_receipt(&self, receipt: &Receipt, fresh: bool) -> bool {
        let Ok(body) = serde_json::to_vec(receipt) else {
            return false;
        };
        let subject = subject::receipts(&self.prefix, &self.node);
        publish_stored(
            &self.js,
            subject,
            receipt_headers(&receipt.order, fresh),
            body,
        )
        .await
    }
}

/// Platform-specific hooks plugged into [`OrderConsumer`].
pub trait OrderHandler: Send + Sync + 'static {
    /// RAII guard keeping the order id claimed while it runs.
    type Claim: Send + Sync;
    /// Optional post-receipt work produced by executing the order (such as Linux's self-update
    /// swap plan).
    type After: Send;

    /// Claims `order_id` for execution or reports why it cannot start right now.
    fn claim(&self, order_id: &str) -> Result<Self::Claim, ClaimBusy>;

    /// Waits until the agent is open to pulling new orders.
    fn wait_open(&self) -> impl Future<Output = ()> + Send {
        async {}
    }

    /// Executes an opened `request` while keeping `delivery` alive with progress acknowledgements.
    fn execute<D: OrderDelivery>(
        &self,
        delivery: &D,
        claim: &Self::Claim,
        resuming: bool,
        expires_at: chrono::DateTime<chrono::Utc>,
        request: ActionRequest,
        ack_wait: Duration,
    ) -> impl Future<Output = (ActionResult, Option<Self::After>)> + Send;

    /// Called right before `claim` is released after the action's result is journaled.
    fn before_release(&self, _after: Option<&mut Self::After>) {}

    /// Number of attempts to store the receipt before NAKing the delivery.
    fn receipt_tries(&self, _after: Option<&Self::After>) -> usize {
        1
    }

    /// Number of attempts to confirm [`Verdict::DoubleAck`] after the receipt is stored.
    fn ack_tries(&self, _after: Option<&Self::After>) -> usize {
        1
    }

    /// Delay between receipt or acknowledgement retries when more than one attempt is configured.
    fn retry_wait(&self) -> Duration {
        RETRY_WAIT
    }

    /// Called when the receipt could not be stored, right before NAKing the delivery.
    fn on_receipt_failed(&self, _after: Option<Self::After>) -> impl Future<Output = ()> + Send {
        async {}
    }

    /// Called after the receipt is stored and acknowledgement attempts have finished.
    fn on_settled(
        &self,
        order: &Order,
        result: &ActionResult,
        fresh: bool,
        acked: bool,
        after: Option<Self::After>,
    ) -> impl Future<Output = ()> + Send;
}

/// Shared JetStream order consumer and delivery pipeline.
pub struct OrderConsumer<H, R = JetStreamReceipts> {
    pub node: String,
    pub journal: Journal,
    pub seal: Arc<SealKey>,
    pub receipts: R,
    pub handler: H,
}

impl<H, R> OrderConsumer<H, R>
where
    H: OrderHandler,
    R: ReceiptSink + 'static,
{
    /// Handles one delivered order: parse, validate id, claim, recall/answer through the journal,
    /// publish receipt, and settle with [`Verdict::Term`], [`Verdict::Nak`], or
    /// [`Verdict::DoubleAck`].
    pub async fn handle<D: OrderDelivery>(&self, delivery: D, ack_wait: Duration) {
        let order: Order = match serde_json::from_slice(delivery.payload()) {
            Ok(order) => order,
            Err(err) => {
                // Without an id no receipt can name the order; it would only come back.
                tracing::warn!(%err, "unreadable order terminated");
                settle_logged(&delivery, Verdict::Term, "").await;
                return;
            }
        };
        if !orbit_proto::is_order_id(&order.id) {
            tracing::warn!(id = %order.id, "order with an invalid id terminated");
            settle_logged(&delivery, Verdict::Term, &order.id).await;
            return;
        }
        let claim = match self.handler.claim(&order.id) {
            Ok(claim) => claim,
            Err(ClaimBusy::Running) => {
                // The run in progress sends the receipt. This copy can come back to the journal.
                tracing::info!(id = %order.id, kind = %order.kind, "order already running");
                return;
            }
            Err(ClaimBusy::Draining) => {
                // The restarted agent runs it, or answers it from the journal.
                tracing::info!(
                    id = %order.id,
                    kind = %order.kind,
                    "order left for after the agent's restart"
                );
                settle_logged(&delivery, Verdict::Nak(DRAIN_REDELIVERY), &order.id).await;
                return;
            }
        };
        let recall = match self.journal.recall(&order.id, &order.kind) {
            Ok(recall) => recall,
            Err(err) => {
                // Without the journal an interrupted write could run twice; NAK so it retries shortly.
                tracing::error!(%err, id = %order.id, "journal recall failed");
                drop(claim);
                settle_logged(&delivery, Verdict::Nak(RETRY_AFTER), &order.id).await;
                return;
            }
        };
        let resuming = recall == Recall::Resume;
        let expires_at = order.expires_at;
        let answered = answer(
            &self.journal,
            &self.node,
            &self.seal,
            &order,
            recall,
            |request| {
                self.handler
                    .execute(&delivery, &claim, resuming, expires_at, request, ack_wait)
            },
        )
        .await;
        let Some(Answered {
            result,
            fresh,
            mut after,
        }) = answered
        else {
            drop(claim);
            settle_logged(&delivery, Verdict::Nak(RETRY_AFTER), &order.id).await;
            return;
        };
        self.handler.before_release(after.as_mut());
        drop(claim);
        let receipt = Receipt {
            order: order.id.clone(),
            result: result.clone(),
        };
        let receipt_tries = self.handler.receipt_tries(after.as_ref()).max(1);
        let retry_wait = self.handler.retry_wait();
        if !retry(receipt_tries, retry_wait, || {
            self.receipts.publish_receipt(&receipt, fresh)
        })
        .await
        {
            tracing::warn!(
                id = %order.id,
                "receipt not stored; the order comes back and the journal answers it"
            );
            self.handler.on_receipt_failed(after).await;
            settle_logged(&delivery, Verdict::Nak(RETRY_AFTER), &order.id).await;
            return;
        }
        let ack_tries = self.handler.ack_tries(after.as_ref()).max(1);
        let acked = retry(ack_tries, retry_wait, || async {
            match settle(&delivery, Verdict::DoubleAck).await {
                Ok(()) => true,
                Err(err) => {
                    tracing::warn!(%err, id = %order.id, "order acknowledgement failed");
                    false
                }
            }
        })
        .await;
        self.handler
            .on_settled(&order, &result, fresh, acked, after)
            .await;
    }

    /// Drives the backpressured on-demand pull loop from `source`, spawning each delivery onto its
    /// own task up to [`ORDER_SLOTS`] in flight.
    pub async fn run_source<S>(
        self: Arc<Self>,
        source: &mut S,
        ack_wait: Duration,
        backoff: PullBackoff,
    ) -> anyhow::Result<()>
    where
        S: PullSource,
        S::Message: OrderDelivery,
    {
        let consumer = Arc::clone(&self);
        pull_on_demand_with_backoff(
            ORDER_SLOTS,
            backoff,
            || self.handler.wait_open(),
            source,
            move |delivery| {
                let consumer = Arc::clone(&consumer);
                async move {
                    consumer.handle(delivery, ack_wait).await;
                }
            },
        )
        .await
        .map_err(|err| anyhow::anyhow!("pull orders: {err}"))
    }
}

impl<H: OrderHandler> OrderConsumer<H, JetStreamReceipts> {
    /// Waits for this node's durable JetStream orders consumer and pulls orders on demand until
    /// a fatal consumer or connection error ends the loop.
    pub async fn run(self: Arc<Self>, js: &jetstream::Context, prefix: &str) -> anyhow::Result<()> {
        let consumer_name = stream::node_consumer(&self.node);
        let orders_stream = stream::orders(prefix);
        let mut waited = false;
        let mut consumer: jetstream::consumer::PullConsumer = loop {
            match js
                .get_consumer_from_stream(&consumer_name, &orders_stream)
                .await
            {
                Ok(consumer) => break consumer,
                Err(err) => {
                    if !waited {
                        tracing::info!(
                            %err,
                            consumer = %consumer_name,
                            "waiting for the Gateway to make this node's consumer"
                        );
                        waited = true;
                    }
                    tokio::time::sleep(CONSUMER_WAIT).await;
                }
            }
        };
        let ack_wait = consumer.info().await?.config.ack_wait;
        tracing::info!(consumer = %consumer_name, ?ack_wait, "pulling orders");
        let mut source = ConsumerPull::new(consumer);
        self.run_source(&mut source, ack_wait, PullBackoff::default_pull())
            .await
    }
}

async fn settle_logged(delivery: &impl Acknowledge, verdict: Verdict, order: &str) {
    if let Err(err) = settle(delivery, verdict).await {
        tracing::warn!(%err, ?verdict, id = %order, "order acknowledgement failed");
    }
}

/// Runs `attempt` up to `tries` times, `wait` apart, until it succeeds.
async fn retry<F: Future<Output = bool>>(
    tries: usize,
    wait: Duration,
    mut attempt: impl FnMut() -> F,
) -> bool {
    for n in 0..tries {
        if n > 0 {
            tokio::time::sleep(wait).await;
        }
        if attempt().await {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use async_nats::jetstream::AckKind;
    use chrono::Utc;
    use orbit_proto::jetstream::testing::{Recorder, Sent};
    use serde_json::json;

    use super::*;

    #[test]
    fn finalized_instance_check_redacts_project_and_deliverable_output() {
        use orbit_proto::instance_check::{Checked, Command};

        let commands =
            [("test", "TOKEN=fixture cargo test"), ("fmt", "cargo fmt")].map(|(id, command)| {
                Command {
                    id: id.into(),
                    command: command.into(),
                    directory: ".".into(),
                    covered: false,
                }
            });
        let result = finalize(
            uuid::Uuid::new_v4(),
            action::INSTANCE_CHECK,
            Ok(json!({
                "exit_code": 1, "project_exit_code": 0, "output": "project TOKEN=synthetic",
                "objective_results": [
                    {"id": "lint", "status": "passed", "exit_code": 0, "seconds": 0.1,
                     "output": "lint TOKEN=synthetic"}
                ],
                "deliverables": [
                    {"id": "test", "command": commands[0].command, "status": "passed",
                     "exit_code": 0, "seconds": 1.0, "output": "tests TOKEN=synthetic"},
                    {"id": "fmt", "command": commands[1].command, "status": "failed",
                     "exit_code": 1, "seconds": 0.5, "output": "format TOKEN=synthetic"}
                ]
            })),
        );
        assert!(result.ok);
        let checked: Checked = serde_json::from_value(result.output).unwrap();
        assert!(checked.answers(&commands));
        assert_eq!(checked.output, "project TOKEN=[REDACTED]");
        assert_eq!(checked.objective_results[0].output, "lint TOKEN=[REDACTED]");
        assert_eq!(checked.deliverables[0].output, "tests TOKEN=[REDACTED]");
        assert_eq!(checked.deliverables[1].output, "format TOKEN=[REDACTED]");
    }

    struct FakeDelivery {
        payload: Vec<u8>,
        acks: Recorder,
    }

    impl FakeDelivery {
        fn new(payload: Vec<u8>) -> (Self, Recorder) {
            let acks = Recorder::default();
            (
                Self {
                    payload,
                    acks: acks.clone(),
                },
                acks,
            )
        }
    }

    impl Acknowledge for FakeDelivery {
        async fn acknowledge(&self, kind: AckKind) -> Result<(), async_nats::Error> {
            self.acks.acknowledge(kind).await
        }

        async fn acknowledge_confirmed(&self) -> Result<(), async_nats::Error> {
            self.acks.acknowledge_confirmed().await
        }
    }

    impl OrderDelivery for FakeDelivery {
        fn payload(&self) -> &[u8] {
            &self.payload
        }
    }

    #[derive(Clone)]
    struct FakeReceipts {
        succeed: Arc<AtomicBool>,
        published: Arc<Mutex<Vec<(Receipt, bool)>>>,
    }

    impl FakeReceipts {
        fn new(succeed: bool) -> Self {
            Self {
                succeed: Arc::new(AtomicBool::new(succeed)),
                published: Arc::default(),
            }
        }
    }

    impl ReceiptSink for FakeReceipts {
        async fn publish_receipt(&self, receipt: &Receipt, fresh: bool) -> bool {
            self.published
                .lock()
                .unwrap()
                .push((receipt.clone(), fresh));
            self.succeed.load(Ordering::SeqCst)
        }
    }

    #[derive(Default)]
    struct TestHandler {
        in_flight: Arc<Mutex<HashSet<String>>>,
        draining: AtomicBool,
        runs: AtomicUsize,
        receipt_failures: AtomicUsize,
        settled: Mutex<Vec<(String, bool, bool)>>,
    }

    struct TestClaim {
        in_flight: Arc<Mutex<HashSet<String>>>,
        id: String,
    }

    impl Drop for TestClaim {
        fn drop(&mut self) {
            self.in_flight.lock().unwrap().remove(&self.id);
        }
    }

    impl OrderHandler for TestHandler {
        type Claim = TestClaim;
        type After = &'static str;

        fn claim(&self, order_id: &str) -> Result<Self::Claim, ClaimBusy> {
            let mut in_flight = self.in_flight.lock().unwrap();
            if in_flight.contains(order_id) {
                return Err(ClaimBusy::Running);
            }
            if self.draining.load(Ordering::SeqCst) {
                return Err(ClaimBusy::Draining);
            }
            in_flight.insert(order_id.to_owned());
            Ok(TestClaim {
                in_flight: Arc::clone(&self.in_flight),
                id: order_id.to_owned(),
            })
        }

        async fn execute<D: OrderDelivery>(
            &self,
            _delivery: &D,
            _claim: &Self::Claim,
            _resuming: bool,
            _expires_at: chrono::DateTime<chrono::Utc>,
            request: ActionRequest,
            _ack_wait: Duration,
        ) -> (ActionResult, Option<Self::After>) {
            self.runs.fetch_add(1, Ordering::SeqCst);
            (
                ActionResult::success(request.id, json!({"kind": request.kind})),
                Some("post"),
            )
        }

        fn retry_wait(&self) -> Duration {
            Duration::ZERO
        }

        async fn on_receipt_failed(&self, _after: Option<Self::After>) {
            self.receipt_failures.fetch_add(1, Ordering::SeqCst);
        }

        async fn on_settled(
            &self,
            order: &Order,
            _result: &ActionResult,
            fresh: bool,
            acked: bool,
            _after: Option<Self::After>,
        ) {
            self.settled
                .lock()
                .unwrap()
                .push((order.id.clone(), fresh, acked));
        }
    }

    fn sealed_payload(id: &str, kind: &str, key: &SealKey) -> Vec<u8> {
        let order = Order::sealed(
            id.into(),
            kind.into(),
            "n1",
            &json!({}),
            Utc::now() + chrono::TimeDelta::minutes(1),
            &key.public(),
        )
        .unwrap();
        serde_json::to_vec(&order).unwrap()
    }

    fn test_consumer(
        dir: &std::path::Path,
        key: &Arc<SealKey>,
        receipts_ok: bool,
    ) -> OrderConsumer<TestHandler, FakeReceipts> {
        OrderConsumer {
            node: "n1".into(),
            journal: Journal::open(dir).unwrap(),
            seal: Arc::clone(key),
            receipts: FakeReceipts::new(receipts_ok),
            handler: TestHandler::default(),
        }
    }

    #[tokio::test]
    async fn unreadable_and_invalid_id_orders_are_terminated() {
        let dir = tempfile::tempdir().unwrap();
        let key = Arc::new(SealKey::generate());
        let consumer = test_consumer(dir.path(), &key, true);

        let (bad_json, acks) = FakeDelivery::new(b"{not-json".to_vec());
        consumer.handle(bad_json, Duration::from_secs(30)).await;
        assert_eq!(acks.sent(), [Sent::Term]);

        let (bad_id, acks) = FakeDelivery::new(sealed_payload("../escape", action::PING, &key));
        consumer.handle(bad_id, Duration::from_secs(30)).await;
        assert_eq!(acks.sent(), [Sent::Term]);
        assert_eq!(consumer.handler.runs.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn draining_and_in_flight_orders_settle_appropriately() {
        let dir = tempfile::tempdir().unwrap();
        let key = Arc::new(SealKey::generate());
        let consumer = test_consumer(dir.path(), &key, true);

        // Already running: ignored without ack/nak so the running task finishes and sends receipt.
        consumer
            .handler
            .in_flight
            .lock()
            .unwrap()
            .insert("op.running.0".into());
        let (dup, acks) = FakeDelivery::new(sealed_payload("op.running.0", action::PING, &key));
        consumer.handle(dup, Duration::from_secs(30)).await;
        assert!(acks.sent().is_empty());

        // Draining: NAKed with DRAIN_REDELIVERY.
        consumer.handler.draining.store(true, Ordering::SeqCst);
        let (draining_msg, acks) =
            FakeDelivery::new(sealed_payload("op.drain.0", action::PING, &key));
        consumer.handle(draining_msg, Duration::from_secs(30)).await;
        assert_eq!(acks.sent(), [Sent::Nak(Some(DRAIN_REDELIVERY))]);
    }

    #[tokio::test]
    async fn receipt_and_journal_failures_nak_with_delay_and_success_double_acks() {
        let dir = tempfile::tempdir().unwrap();
        let key = Arc::new(SealKey::generate());

        // 1. Receipt store failure -> NAK(RETRY_AFTER), journal keeps the result so retry answers
        // from journal without running the action again.
        let consumer = test_consumer(dir.path(), &key, false);
        let payload = sealed_payload("op.ping.0", action::PING, &key);
        let (first, first_acks) = FakeDelivery::new(payload.clone());
        consumer.handle(first, Duration::from_secs(30)).await;
        assert_eq!(first_acks.sent(), [Sent::Nak(Some(RETRY_AFTER))]);
        assert_eq!(consumer.handler.runs.load(Ordering::SeqCst), 1);
        assert_eq!(consumer.handler.receipt_failures.load(Ordering::SeqCst), 1);
        assert!(consumer.handler.settled.lock().unwrap().is_empty());

        // 2. Redelivery once receipts succeed -> DoubleAck and answered from journal (fresh=false).
        consumer.receipts.succeed.store(true, Ordering::SeqCst);
        let (retry_msg, retry_acks) = FakeDelivery::new(payload);
        consumer.handle(retry_msg, Duration::from_secs(30)).await;
        assert_eq!(retry_acks.sent(), [Sent::DoubleAck]);
        assert_eq!(
            consumer.handler.runs.load(Ordering::SeqCst),
            1,
            "redelivery must answer from journal"
        );
        assert_eq!(
            *consumer.handler.settled.lock().unwrap(),
            [("op.ping.0".into(), false, true)]
        );

        // 3. Fresh order success -> DoubleAck with fresh=true.
        let (fresh_msg, fresh_acks) =
            FakeDelivery::new(sealed_payload("op.ping.1", action::PING, &key));
        consumer.handle(fresh_msg, Duration::from_secs(30)).await;
        assert_eq!(fresh_acks.sent(), [Sent::DoubleAck]);
        assert_eq!(consumer.handler.runs.load(Ordering::SeqCst), 2);
        assert_eq!(
            consumer.handler.settled.lock().unwrap()[1],
            ("op.ping.1".into(), true, true)
        );

        // 4. Journal write failure -> NAK(RETRY_AFTER).
        let broken_dir = tempfile::tempdir().unwrap();
        let broken_consumer = test_consumer(broken_dir.path(), &key, true);
        // Remove the journal directory so `journal.start` fails with NotFound.
        std::fs::remove_dir_all(broken_dir.path()).unwrap();
        let (unwritable, unwritable_acks) =
            FakeDelivery::new(sealed_payload("op.ping.2", action::PING, &key));
        broken_consumer
            .handle(unwritable, Duration::from_secs(30))
            .await;
        assert_eq!(unwritable_acks.sent(), [Sent::Nak(Some(RETRY_AFTER))]);
        assert_eq!(broken_consumer.handler.runs.load(Ordering::SeqCst), 0);

        // 5. Corrupted journal entry -> `journal.recall` fails with InvalidData, action does not
        // run, and the delivery is NAKed with RETRY_AFTER.
        std::fs::write(dir.path().join("op.corrupt.0.json"), b"{bad").unwrap();
        let (corrupt, corrupt_acks) =
            FakeDelivery::new(sealed_payload("op.corrupt.0", action::DATABASE_WRITE, &key));
        consumer.handle(corrupt, Duration::from_secs(30)).await;
        assert_eq!(corrupt_acks.sent(), [Sent::Nak(Some(RETRY_AFTER))]);
        assert_eq!(consumer.handler.runs.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn stop_self_runs_only_for_a_succeeded_node_remove() {
        let ok = ActionResult::success(uuid::Uuid::nil(), json!({"stopping": true}));
        let failed = ActionResult::failure(uuid::Uuid::nil(), "node.busy");
        assert!(should_stop_self(action::NODE_REMOVE, &ok));
        assert!(!should_stop_self(action::NODE_REMOVE, &failed));
        assert!(!should_stop_self(action::NODE_SETUP, &ok));
        assert!(!should_stop_self(action::PING, &ok));
    }

    #[tokio::test]
    #[ignore = "requires ORBIT_TEST_NATS_SERVER"]
    async fn live_nats_on_demand_order_consumer_handles_and_double_acks() {
        use futures::StreamExt as _;

        struct KillOnDrop(std::process::Child);
        impl Drop for KillOnDrop {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }

        let binary = std::env::var("ORBIT_TEST_NATS_SERVER")
            .expect("set ORBIT_TEST_NATS_SERVER to the test binary");
        let dir = tempfile::tempdir().unwrap();
        let ports = dir.path().join("ports");
        std::fs::create_dir(&ports).unwrap();
        let _server = KillOnDrop(
            std::process::Command::new(binary)
                .args(["-js", "-a", "127.0.0.1", "-p", "-1", "-sd"])
                .arg(dir.path().join("js"))
                .arg("--ports_file_dir")
                .arg(&ports)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap(),
        );
        let mut url = None;
        for _ in 0..100 {
            url = std::fs::read_dir(&ports)
                .into_iter()
                .flatten()
                .flatten()
                .find_map(|entry| {
                    let ports: serde_json::Value =
                        serde_json::from_slice(&std::fs::read(entry.path()).ok()?).ok()?;
                    ports["nats"][0].as_str().map(str::to_owned)
                });
            if url.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let url = url.expect("nats-server wrote no ports file");

        let (prefix, node) = ("orbit", "n1");
        let client = async_nats::connect(&url).await.unwrap();
        let js = jetstream::new(client.clone());
        let queue = |name: String, subject: String| jetstream::stream::Config {
            name,
            subjects: vec![subject],
            retention: jetstream::stream::RetentionPolicy::WorkQueue,
            ..Default::default()
        };
        let orders_stream = js
            .create_stream(queue(stream::orders(prefix), subject::orders_all(prefix)))
            .await
            .unwrap();
        js.create_stream(queue(
            stream::receipts(prefix),
            subject::receipts_all(prefix),
        ))
        .await
        .unwrap();
        orders_stream
            .create_consumer(jetstream::consumer::pull::Config {
                durable_name: Some(stream::node_consumer(node)),
                filter_subject: subject::orders(prefix, node),
                ack_policy: jetstream::consumer::AckPolicy::Explicit,
                ack_wait: Duration::from_secs(5),
                max_ack_pending: stream::ORDER_ACK_PENDING,
                ..Default::default()
            })
            .await
            .unwrap();
        let mut receipts = client
            .subscribe(subject::receipts(prefix, node))
            .await
            .unwrap();
        client.flush().await.unwrap();

        let journal_dir = tempfile::tempdir().unwrap();
        let key = Arc::new(SealKey::generate());
        let consumer = Arc::new(OrderConsumer {
            node: node.into(),
            journal: Journal::open(journal_dir.path()).unwrap(),
            seal: Arc::clone(&key),
            receipts: JetStreamReceipts::new(js.clone(), prefix.into(), node.into()),
            handler: TestHandler::default(),
        });
        let runner = tokio::spawn({
            let consumer = Arc::clone(&consumer);
            let js = js.clone();
            async move { consumer.run(&js, prefix).await }
        });

        js.publish(
            subject::orders(prefix, node),
            sealed_payload("op.live.0", action::PING, &key).into(),
        )
        .await
        .unwrap()
        .await
        .unwrap();

        let msg = tokio::time::timeout(Duration::from_secs(10), receipts.next())
            .await
            .expect("receipt arrives")
            .unwrap();
        let receipt: Receipt = serde_json::from_slice(&msg.payload).unwrap();
        assert_eq!(receipt.order, "op.live.0");
        assert!(receipt.result.ok);

        let mut pull_consumer: jetstream::consumer::PullConsumer = js
            .get_consumer_from_stream(stream::node_consumer(node), stream::orders(prefix))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while pull_consumer.info().await.unwrap().num_ack_pending != 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("order was double-acked");
        runner.abort();
    }
}
