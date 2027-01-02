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
pub use orbit_proto::jetstream::ACK_WAIT;
use orbit_proto::jetstream::{
    Acknowledge, DirectPull, PULL_RETRY_INITIAL, PullBackoff, PullSource, Verdict, publish_stored,
    pull_on_demand_with_backoff, settle,
};
use orbit_proto::seal::SealKey;
use orbit_proto::{
    ActionError, ActionRequest, ActionResult, Order, Receipt, action, stream, subject,
};

use crate::journal::{Answered, Journal, Recall, answer};

/// The longest wait before the agent pulls from its durable consumer again after a failed pull, such as while the Hub
/// has not made the consumer yet.
pub(crate) const CONSUMER_WAIT: Duration = Duration::from_secs(2);
/// Orders running concurrently per node.
pub const ORDER_SLOTS: usize = stream::ORDER_SLOTS;
/// Redelivery delay when JetStream should retry an order whose journal entry or receipt failed.
pub const RETRY_AFTER: Duration = Duration::from_secs(5);
/// Redelivery delay for an order that arrived while the agent was draining to restart itself.
pub const DRAIN_REDELIVERY: Duration = Duration::from_secs(5);
/// Delay between receipt or acknowledgement retries for actions that request multiple tries.
pub const RETRY_WAIT: Duration = Duration::from_secs(1);

/// Redacts `Err` output and the named command-output fields in `Ok` results and failure details
/// ([`orbit_redact::COMMAND_OUTPUT_FIELDS`]; a failure's details travel as its receipt's `output`) with [`orbit_redact::redact_credentials`] before they
/// enter the journal or receipts stream. Data results stay intact and keep their own redaction
/// rules (for example, `database.read` redacts only its connection password plus `redact_text`).
pub fn finalize(
    id: uuid::Uuid,
    kind: &str,
    result: Result<serde_json::Value, ActionError>,
) -> ActionResult {
    match result {
        Ok(mut output) => {
            orbit_redact::redact_command_output(kind, &mut output);
            ActionResult::success(id, output)
        }
        // One place for every action: a failed step's output can carry a secret, and the error reaches the Hub.
        Err(error) => {
            let mut details = error.details().cloned().unwrap_or_default();
            orbit_redact::redact_command_output(kind, &mut details);
            ActionResult::failure_with_output(
                id,
                error.map_message(|text| orbit_redact::redact_credentials(&text)),
                details,
            )
        }
    }
}

/// Why an order cannot start right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimBusy {
    /// Another task in this agent is already running this order.
    Running,
    /// The agent is draining to restart itself and refuses new orders.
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
    fn publish_receipt(&self, receipt: &Receipt) -> impl Future<Output = bool> + Send;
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
    async fn publish_receipt(&self, receipt: &Receipt) -> bool {
        let Ok(body) = serde_json::to_vec(receipt) else {
            return false;
        };
        let subject = subject::receipts(&self.prefix, &self.node);
        publish_stored(&self.js, subject, body).await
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
        if order.kind == action::INSTANCE_CREATE {
            tracing::info!(order = %order.id, "create received");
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
        let (id, kind) = (order.id.clone(), order.kind.clone());
        let recalled = self
            .journal
            .off_worker(move |journal| journal.recall(&id, &kind));
        let recall = match recalled.await {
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
            self.receipts.publish_receipt(&receipt)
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
    /// Pulls orders on demand from this node's durable JetStream consumer until a fatal consumer or connection error
    /// ends the loop. The Hub makes the consumer; until it has, each pull fails and is tried again.
    ///
    /// `ack_wait` is the consumer's acknowledgement wait: [`ACK_WAIT`] on every consumer the Hub makes, so the agent
    /// does not ask the server for it.
    pub async fn run(
        self: Arc<Self>,
        js: &jetstream::Context,
        prefix: &str,
        ack_wait: Duration,
    ) -> anyhow::Result<()> {
        let consumer = stream::node_consumer(&self.node);
        tracing::info!(%consumer, ?ack_wait, "pulling orders");
        let mut source = DirectPull::new(js.clone(), &stream::orders(prefix), &consumer);
        self.run_source(
            &mut source,
            ack_wait,
            PullBackoff::new(PULL_RETRY_INITIAL, CONSUMER_WAIT),
        )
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
pub(crate) use tests::{FakeDelivery, FakeReceipts, sealed_payload};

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
    use crate::test_nats::Nats;

    #[test]
    fn finalized_instance_check_redacts_project_and_deliverable_output() {
        use orbit_proto::instance_check::Checked;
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
                    {"id": "test", "command": "TOKEN=fixture cargo test", "status": "passed",
                     "exit_code": 0, "seconds": 1.0, "output": "tests TOKEN=synthetic"},
                    {"id": "fmt", "command": "cargo fmt", "status": "failed",
                     "exit_code": 1, "seconds": 0.5, "output": "format TOKEN=synthetic"}
                ]
            })),
        );
        assert!(result.ok);
        let checked: Checked = serde_json::from_value(result.output).unwrap();
        assert_eq!(checked.output, "project TOKEN=[REDACTED]");
        assert_eq!(checked.objective_results[0].output, "lint TOKEN=[REDACTED]");
        assert_eq!(checked.deliverables[0].output, "tests TOKEN=[REDACTED]");
        assert_eq!(checked.deliverables[1].output, "format TOKEN=[REDACTED]");
    }

    #[test]
    fn finalized_instance_exec_redacts_success_and_timeout_details() {
        let executed = json!({
            "exit_code": null, "timed_out": true, "truncated": false, "duration_ms": 1000,
            "stdout": "API_SECRET=synthetic\n[DB_PASSWORD] => synthetic\n[KEY] => synthetic-value",
            "stderr": "Authorization: Bearer synthetic-value\nsent Basic YTpi and Basic YTpiYw==",
        });
        let clean = json!({
            "exit_code": null, "timed_out": true, "truncated": false, "duration_ms": 1000,
            "stdout": "API_SECRET=[REDACTED]\n[DB_PASSWORD] => [REDACTED]\n[KEY] => [REDACTED]",
            "stderr": "Authorization: [REDACTED]\nsent Basic [REDACTED] and Basic [REDACTED]",
        });
        let id = uuid::Uuid::new_v4();
        let done = finalize(id, action::INSTANCE_EXEC, Ok(executed.clone()));
        assert_eq!(done.output, clean);
        let failed = finalize(
            id,
            action::INSTANCE_EXEC,
            Err(
                ActionError::coded("instance.exec_timeout", "TOKEN=synthetic")
                    .with_details(executed),
            ),
        );
        assert!(!failed.ok);
        assert_eq!(failed.error_code.as_deref(), Some("instance.exec_timeout"));
        assert_eq!(failed.output, clean);
        // The journal answers a resent order with the same clean text.
        let dir = tempfile::tempdir().unwrap();
        let journal = Journal::open(dir.path()).unwrap();
        journal.put("op.1", action::INSTANCE_EXEC, &failed).unwrap();
        assert_eq!(
            journal.recall("op.1", action::INSTANCE_EXEC).unwrap(),
            Recall::Answer(failed.clone())
        );
        assert!(!failed.error.unwrap().contains("synthetic"));
    }

    pub(crate) struct FakeDelivery {
        payload: Vec<u8>,
        acks: Recorder,
    }

    impl FakeDelivery {
        pub(crate) fn new(payload: Vec<u8>) -> (Self, Recorder) {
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
    pub(crate) struct FakeReceipts {
        succeed: Arc<AtomicBool>,
        pub(crate) published: Arc<Mutex<Vec<Receipt>>>,
    }

    impl FakeReceipts {
        pub(crate) fn new(succeed: bool) -> Self {
            Self {
                succeed: Arc::new(AtomicBool::new(succeed)),
                published: Arc::default(),
            }
        }
    }

    impl ReceiptSink for FakeReceipts {
        async fn publish_receipt(&self, receipt: &Receipt) -> bool {
            self.published.lock().unwrap().push(receipt.clone());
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
        /// The journal's folder, which goes away while an order runs.
        loses: Option<std::path::PathBuf>,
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
            if let Some(journal) = &self.loses {
                std::fs::remove_dir_all(journal).unwrap();
            }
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

    pub(crate) fn sealed_payload(id: &str, kind: &str, key: &SealKey) -> Vec<u8> {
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

        // 6. The result cannot be stored -> NAK(RETRY_AFTER), and nobody is told of a result.
        let lost_dir = tempfile::tempdir().unwrap();
        let mut losing = test_consumer(lost_dir.path(), &key, true);
        losing.handler.loses = Some(lost_dir.path().to_owned());
        let (lost, lost_acks) = FakeDelivery::new(sealed_payload("op.ping.3", action::PING, &key));
        losing.handle(lost, Duration::from_secs(30)).await;
        assert_eq!(lost_acks.sent(), [Sent::Nak(Some(RETRY_AFTER))]);
        assert_eq!(losing.handler.runs.load(Ordering::SeqCst), 1);
        for failed in [&broken_consumer, &losing] {
            assert!(failed.receipts.published.lock().unwrap().is_empty());
            assert!(failed.handler.settled.lock().unwrap().is_empty());
            assert!(failed.handler.in_flight.lock().unwrap().is_empty());
        }
    }

    /// Holds the runtime's only thread for blocking work, once what was queued there before is done.
    struct Held {
        began: tokio::sync::oneshot::Receiver<()>,
        /// Dropped, it lets the thread go.
        _release: std::sync::mpsc::Sender<()>,
    }

    impl Held {
        fn queue() -> Self {
            let (begins, began) = tokio::sync::oneshot::channel();
            let (release, released) = std::sync::mpsc::channel::<()>();
            tokio::task::spawn_blocking(move || {
                let _ = begins.send(());
                let _ = released.recv();
            });
            Self {
                began,
                _release: release,
            }
        }

        /// Lets the thread do what was queued since, up to a new hold.
        async fn step(self) -> Self {
            let mut next = Self::queue();
            drop(self);
            (&mut next.began).await.unwrap();
            next
        }
    }

    /// The recall, the start and the result of an order each wait for the thread for blocking work. The worker thread is free
    /// meanwhile, and the order goes no further than the journal did.
    #[test]
    fn each_journal_access_of_an_order_leaves_the_worker_thread_free() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let key = Arc::new(SealKey::generate());
            let consumer = test_consumer(dir.path(), &key, true);
            let id = "op.ping.0";
            let (delivery, acks) = FakeDelivery::new(sealed_payload(id, action::PING, &key));
            let stored = || consumer.journal.get(id).unwrap().map(|entry| entry.result);
            let runs = || consumer.handler.runs.load(Ordering::SeqCst);
            let mut handled = std::pin::pin!(consumer.handle(delivery, ACK_WAIT));

            let mut held = Held::queue();
            (&mut held.began).await.unwrap();
            assert!(futures::poll!(&mut handled).is_pending(), "it recalls");
            held = held.step().await;
            assert!(futures::poll!(&mut handled).is_pending(), "it starts");
            assert_eq!((stored(), runs()), (None, 0));
            held = held.step().await;
            assert_eq!((stored(), runs()), (Some(None), 0));
            assert!(futures::poll!(&mut handled).is_pending(), "it ran");
            assert_eq!((stored(), runs()), (Some(None), 1));
            assert!(consumer.receipts.published.lock().unwrap().is_empty());
            assert!(acks.sent().is_empty());

            drop(held);
            handled.await;
            assert!(stored().flatten().is_some_and(|result| result.ok));
            assert_eq!(acks.sent(), [Sent::DoubleAck]);
        });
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

    /// The order loop of an agent that may not ask for consumer or stream information, as in an account without
    /// JetStream. It starts before the Hub made its consumer, handles one order, reconnects and handles another,
    /// without one refused request. Another node used each order's id as its `Nats-Msg-Id` first; the receipts are
    /// stored all the same.
    #[tokio::test]
    #[ignore = "requires ORBIT_TEST_NATS_SERVER"]
    async fn live_nats_the_order_loop_needs_no_consumer_info_and_no_message_id_suppresses_a_receipt()
     {
        let nats = Nats::start_with(
            r#"authorization { users: [
                { user: hub, password: hub }
                { user: agent, password: agent, permissions: { publish: {
                    allow: ">", deny: ["$JS.API.CONSUMER.INFO.>", "$JS.API.STREAM.INFO.>"] } } }
            ] }"#,
        )
        .await;
        let as_user = |name: &str| {
            async_nats::ConnectOptions::with_user_and_password(name.into(), name.into())
        };
        let (prefix, node) = ("orbit", "n1");
        let js = jetstream::new(as_user("hub").connect(&nats.url).await.unwrap());
        let (events, mut seen) = tokio::sync::mpsc::unbounded_channel();
        let agent = as_user("agent")
            .event_callback(move |event| {
                let _ = events.send(event);
                async {}
            })
            .connect(&nats.url)
            .await
            .unwrap();

        let journal_dir = tempfile::tempdir().unwrap();
        let key = Arc::new(SealKey::generate());
        let agent_js = jetstream::new(agent.clone());
        let consumer = Arc::new(OrderConsumer {
            node: node.into(),
            journal: Journal::open(journal_dir.path()).unwrap(),
            seal: Arc::clone(&key),
            receipts: JetStreamReceipts::new(agent_js.clone(), prefix.into(), node.into()),
            handler: TestHandler::default(),
        });
        let runner = tokio::spawn({
            let consumer = Arc::clone(&consumer);
            async move { consumer.run(&agent_js, prefix, ACK_WAIT).await }
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!runner.is_finished(), "a missing consumer ends no loop");

        let queue = |name: String, subject: String| jetstream::stream::Config {
            name,
            subjects: vec![subject],
            retention: jetstream::stream::RetentionPolicy::WorkQueue,
            ..Default::default()
        };
        let orders = js
            .create_stream(queue(stream::orders(prefix), subject::orders_all(prefix)))
            .await
            .unwrap();
        let receipts = js
            .create_stream(queue(
                stream::receipts(prefix),
                subject::receipts_all(prefix),
            ))
            .await
            .unwrap();
        let mut pulled = orders
            .create_consumer(jetstream::consumer::pull::Config {
                durable_name: Some(stream::node_consumer(node)),
                filter_subject: subject::orders(prefix, node),
                ack_policy: jetstream::consumer::AckPolicy::Explicit,
                ack_wait: ACK_WAIT,
                max_ack_pending: stream::ORDER_ACK_PENDING,
                ..Default::default()
            })
            .await
            .unwrap();

        for id in ["op.live.0", "op.live.1"] {
            let mut forged = async_nats::HeaderMap::new();
            forged.insert("Nats-Msg-Id", id);
            js.publish_with_headers(subject::receipts(prefix, "n2"), forged, "forged".into())
                .await
                .unwrap()
                .await
                .unwrap();
            js.publish(
                subject::orders(prefix, node),
                sealed_payload(id, action::PING, &key).into(),
            )
            .await
            .unwrap()
            .await
            .unwrap();
            let settled = async {
                loop {
                    let info = pulled.info().await.unwrap();
                    if (info.num_pending, info.num_ack_pending) == (0, 0) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            };
            tokio::time::timeout(Duration::from_secs(10), settled)
                .await
                .expect("the order is acknowledged");
            let stored = receipts
                .get_last_raw_message_by_subject(&subject::receipts(prefix, node))
                .await
                .unwrap();
            let receipt: Receipt = serde_json::from_slice(&stored.payload).unwrap();
            assert_eq!(receipt.order, id, "the receipt was suppressed");
            assert!(receipt.result.ok);
            assert!(stored.headers.get("Nats-Msg-Id").is_none());
            if id == "op.live.0" {
                while seen.try_recv().is_ok_and(|event| {
                    assert!(
                        !matches!(event, async_nats::Event::ServerError(_)),
                        "{event}"
                    );
                    true
                }) {}
                agent.force_reconnect().await.unwrap();
                let connected = async {
                    while !matches!(seen.recv().await, Some(async_nats::Event::Connected)) {}
                };
                tokio::time::timeout(Duration::from_secs(5), connected)
                    .await
                    .expect("the agent reconnects");
            }
        }
        agent.flush().await.unwrap();
        while let Ok(event) = seen.try_recv() {
            assert!(
                !matches!(event, async_nats::Event::ServerError(_)),
                "{event}"
            );
        }
        assert_eq!(consumer.handler.runs.load(Ordering::SeqCst), 2);
        runner.abort();
    }
}
