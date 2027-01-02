//! The agent's order journal (Orbit's ADR 0271): records when an order starts and then stores its result.
//! A resent order with a result is answered from here. A started order without a result recovers if resent, unless its
//! kind runs at most once ([`at_most_once`]): then it fails as interrupted and never runs twice.
//! An order whose id names another kind is refused. The Linux and macOS agents share it, for the orders from NATS
//! ([`crate::orders`]) and those from the message bus ([`crate::bus_orders`]) alike. One file per order, written to a
//! temporary name, synced and renamed, so a crash leaves the old state or the new one. Results may
//! hold secrets, so the folder is root only.

use std::fs;
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use orbit_proto::rpc::OrderOutcomeReply;
use orbit_proto::seal::SealKey;
use orbit_proto::{ActionError, ActionRequest, ActionResult, Order, action, is_order_id};
use serde::{Deserialize, Serialize};

/// How long a result stays: longer than the orders stream keeps an order.
pub const KEEP: Duration = Duration::from_secs(7 * 24 * 3600);

/// One order the agent started or fenced, with its result once it settles.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub kind: String,
    pub result: Option<ActionResult>,
}

/// What the journal knows about an order that arrives.
#[derive(Debug, Clone, PartialEq)]
pub enum Recall {
    /// The order never started here: it runs.
    New,
    /// The order started and may have made changes before a restart: it runs again and recovers.
    Resume,
    /// The answer for the order, from the journal. Nothing runs.
    Answer(ActionResult),
}

/// Whether an order of `kind` must never run a second time. A `database.write` runs its SQL in autocommit: when the
/// agent stopped after the database committed and before the journal stored the result, running it again would apply
/// the write twice. A `ci.scaleset_run` consumes a one-use GitHub Actions JIT configuration and runs an ephemeral job.
/// A `macos.app_sign` order publishes signed artifact chunks under one single-use output object key: when the agent
/// stopped mid-signing or mid-upload, re-running the same order would risk ambiguous or corrupted output; the caller
/// must issue a fresh order with a new output key. An `instance.exec` runs a caller's command, which may have any effect:
/// its caller decides whether to send another.
pub fn at_most_once(kind: &str) -> bool {
    matches!(
        kind,
        action::DATABASE_WRITE
            | action::CI_SCALESET_RUN
            | action::MACOS_APP_SIGN
            | action::MACOS_IOS_DELIVERY
            | action::INSTANCE_EXEC
    )
}

/// The failure of an at-most-once order that started and has no stored result.
fn interrupted(kind: &str) -> ActionError {
    match kind {
        action::DATABASE_WRITE => ActionError::coded(
            "database.write_outcome_unknown",
            "the agent stopped while the database.write ran; it may have committed",
        ),
        action::CI_SCALESET_RUN => ActionError::coded(
            "ci.scaleset_interrupted",
            "the agent stopped while the ci.scaleset_run ran; the one-use JIT configuration cannot be replayed",
        ),
        action::MACOS_APP_SIGN => ActionError::coded(
            "operation.interrupted",
            "macos.app_sign was interrupted before completion; send a fresh signing order with a new output key",
        ),
        action::MACOS_IOS_DELIVERY => ActionError::coded(
            "operation.interrupted",
            "macos.ios_delivery was interrupted before completion; inspect state or send a fresh order with a new id",
        ),
        action::INSTANCE_EXEC => ActionError::coded(
            orbit_proto::instance_exec::error_code::INTERRUPTED,
            "the agent stopped while the command ran; it may have finished, and it is not run again",
        ),
        _ => ActionError::coded(
            "operation.interrupted",
            format!("the agent stopped while the {kind} ran; it may have committed"),
        ),
    }
}

/// The answer to one delivery of an order.
#[derive(Debug)]
pub struct Answered<T> {
    pub result: ActionResult,
    /// The action ran for this delivery: the receipt is its first answer and may carry the order id as its message id.
    pub fresh: bool,
    /// Work the action left for after its receipt, such as the agent Tool's swap on Linux.
    pub after: Option<T>,
}

/// Answers `order` from what the journal `recall`s, a refusal, or by running it with `run`. The journal records the
/// start before `run` and the result after it. Answers `None` when the journal could not record either: the order stays
/// unacknowledged and comes back.
pub async fn answer<T, F, Fut>(
    journal: &Journal,
    node: &str,
    seal: &SealKey,
    order: &Order,
    recall: Recall,
    run: F,
) -> Option<Answered<T>>
where
    F: FnOnce(ActionRequest) -> Fut,
    Fut: Future<Output = (ActionResult, Option<T>)>,
{
    let refused = |result| {
        Some(Answered {
            result,
            fresh: false,
            after: None,
        })
    };
    if let Recall::Answer(result) = recall {
        return refused(result);
    }
    if chrono::Utc::now() > order.expires_at {
        tracing::info!(id = %order.id, kind = %order.kind, "expired order refused");
        return refused(ActionResult::failure(
            uuid::Uuid::nil(),
            "order expired before the node ran it",
        ));
    }
    let params = match order.open(node, seal) {
        Ok(params) => params,
        Err(err) => {
            // Sealed to another key, or lifted from another order: nothing runs.
            tracing::warn!(id = %order.id, kind = %order.kind, %err, "order refused: its params do not open");
            return refused(ActionResult::failure(
                uuid::Uuid::nil(),
                format!("{err}: the order's params do not open with this node's seal key"),
            ));
        }
    };
    let resuming = recall == Recall::Resume;
    perform(journal, &order.id, &order.kind, resuming, params, run).await
}

/// Runs the order `id` with `run`. The journal records the start before it, unless the order is `resuming`, and the result
/// after it. Answers `None` when the journal could not record either: the order has no answer yet and comes back.
///
/// The caller holds the order's claim, recalled it under that, and checked the order.
pub async fn perform<T, F, Fut>(
    journal: &Journal,
    id: &str,
    kind: &str,
    resuming: bool,
    params: serde_json::Value,
    run: F,
) -> Option<Answered<T>>
where
    F: FnOnce(ActionRequest) -> Fut,
    Fut: Future<Output = (ActionResult, Option<T>)>,
{
    let (order, of) = (id.to_owned(), kind.to_owned());
    if !resuming
        && let Err(err) = journal
            .off_worker(move |journal| journal.start(&order, &of))
            .await
    {
        tracing::error!(%err, %id, "could not journal order start");
        return None;
    }
    tracing::info!(%id, %kind, "order");
    let request = ActionRequest {
        id: uuid::Uuid::new_v4(),
        kind: kind.to_owned(),
        params,
    };
    let (result, after) = run(request).await;
    let (order, of) = (id.to_owned(), kind.to_owned());
    let stored = journal.off_worker(move |journal| {
        journal.put(&order, &of, &result)?;
        Ok(result)
    });
    let result = match stored.await {
        Ok(result) => result,
        Err(err) => {
            // Without the journal a resend would run the action again; leave the order unanswered.
            tracing::error!(%err, %id, "journal write failed");
            return None;
        }
    };
    Some(Answered {
        result,
        fresh: true,
        after,
    })
}

#[derive(Debug, Clone)]
pub struct Journal {
    dir: PathBuf,
}

impl Journal {
    /// Opens (and creates, mode 0700) the journal folder.
    pub fn open(dir: &Path) -> std::io::Result<Self> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
        Ok(Self {
            dir: dir.to_owned(),
        })
    }

    /// Does `work` on a thread that may block. Its reads and disk syncs would otherwise hold up every other task of the
    /// worker thread, such as the acknowledgements of the orders beside it.
    ///
    /// Once it began, `work` ends even if the future is dropped. So the caller holds the order's claim and is not cancelled
    /// while it waits, or a late write could undo that of the order's next run.
    ///
    /// # Errors
    ///
    /// Returns the error of `work`, or one that says that it panicked or that the runtime ended before it began.
    pub(crate) async fn off_worker<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Self) -> std::io::Result<T> + Send + 'static,
    ) -> std::io::Result<T> {
        let journal = self.clone();
        tokio::task::spawn_blocking(move || work(&journal)).await?
    }

    fn path(&self, order: &str) -> Option<PathBuf> {
        is_order_id(order).then(|| self.dir.join(format!("{order}.json")))
    }

    /// The stored kind and optional result of `order`, or `Ok(None)` when no entry exists yet.
    ///
    /// # Errors
    ///
    /// Returns [`std::io::ErrorKind::InvalidInput`] for an invalid order id, [`std::io::ErrorKind::InvalidData`] when
    /// the stored entry is corrupted JSON, or any other I/O error from reading the file.
    pub fn get(&self, order: &str) -> std::io::Result<Option<Entry>> {
        let path = self.path(order).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid order id")
        })?;
        let text = match fs::read(&path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
        };
        let entry = serde_json::from_slice(&text)
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
        Ok(Some(entry))
    }

    /// What the journal knows about `order` arriving as `kind`. A result under the same kind answers it, and a result or
    /// start under another kind refuses it, so an id reused for another action never gets that action's result and
    /// nothing runs. A started at-most-once order without a result is stored and answered as interrupted.
    ///
    /// # Errors
    ///
    /// Returns an I/O error when the order id is invalid, an existing entry cannot be read or parsed, or the
    /// interrupted answer could not be stored.
    pub fn recall(&self, order: &str, kind: &str) -> std::io::Result<Recall> {
        let Some(stored) = self.get(order)? else {
            return Ok(Recall::New);
        };
        if stored.kind != kind {
            tracing::warn!(id = %order, %kind, ran = %stored.kind, "order refused: its id ran as another kind");
            return Ok(Recall::Answer(ActionResult::failure(
                uuid::Uuid::nil(),
                format!(
                    "order {order} already ran as {}; refused as {kind}",
                    stored.kind
                ),
            )));
        }
        match stored.result {
            Some(result) => {
                tracing::info!(id = %order, %kind, "order answered from the journal");
                Ok(Recall::Answer(result))
            }
            None if at_most_once(kind) => {
                tracing::warn!(id = %order, %kind, "interrupted order refused: it runs at most once");
                let result = ActionResult::failure(uuid::Uuid::nil(), interrupted(kind));
                self.put(order, kind, &result)?;
                Ok(Recall::Answer(result))
            }
            None => Ok(Recall::Resume),
        }
    }

    /// What became of `order`, of which `running` says whether the agent has it now. It changes nothing. The caller keeps the order
    /// from ending in between, or one that just ended would look interrupted.
    ///
    /// # Errors
    /// The words of a failed `order.outcome` call: the id is invalid, or the journal cannot be read.
    pub fn outcome(&self, order: &str, running: bool) -> Result<OrderOutcomeReply, String> {
        if !is_order_id(order) {
            return Err("validation.failed: invalid order id".into());
        }
        let entry = self
            .get(order)
            .map_err(|err| format!("order.outcome_failed: could not read the journal: {err}"))?;
        Ok(match entry {
            Some(Entry {
                result: Some(result),
                ..
            }) => OrderOutcomeReply::Ended(result),
            _ if running => OrderOutcomeReply::Running,
            Some(_) => OrderOutcomeReply::Interrupted,
            None => OrderOutcomeReply::Unknown,
        })
    }

    /// Stores the kind and result of `order` durably before the receipt goes out.
    pub fn put(&self, order: &str, kind: &str, result: &ActionResult) -> std::io::Result<()> {
        self.write(order, kind, Some(result.clone()))
    }

    /// Records that an order may have made changes before a restart.
    pub fn start(&self, order: &str, kind: &str) -> std::io::Result<()> {
        self.write(order, kind, None)
    }

    fn write(&self, order: &str, kind: &str, result: Option<ActionResult>) -> std::io::Result<()> {
        let path = self.path(order).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid order id")
        })?;
        let entry = Entry {
            kind: kind.to_owned(),
            result,
        };
        let body = serde_json::to_vec(&entry).map_err(std::io::Error::other)?;
        orbit_atomic_file::Publish::new(0o600).write(&path, &body)
    }

    /// Deletes results older than [`KEEP`]. Answers how many went.
    pub fn prune(&self) -> std::io::Result<usize> {
        let now = SystemTime::now();
        let mut removed = 0;
        for entry in fs::read_dir(&self.dir)? {
            let entry = entry?;
            let old = entry
                .metadata()?
                .modified()
                .ok()
                .and_then(|m| now.duration_since(m).ok())
                .is_some_and(|age| age > KEEP);
            if old {
                fs::remove_file(entry.path())?;
                removed += 1;
            }
        }
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn an_outcome_is_ended_only_with_a_result_and_is_no_write() {
        let dir = tempfile::tempdir().unwrap();
        let journal = Journal::open(dir.path()).unwrap();
        let kind = action::CI_SCALESET_RUN;
        let outcome = |running| journal.outcome("op.1", running).unwrap();
        assert_eq!(outcome(false), OrderOutcomeReply::Unknown);
        assert_eq!(outcome(true), OrderOutcomeReply::Running, "it waits");
        journal.start("op.1", kind).unwrap();
        assert_eq!(outcome(true), OrderOutcomeReply::Running);
        assert_eq!(outcome(false), OrderOutcomeReply::Interrupted);
        assert_eq!(journal.get("op.1").unwrap().unwrap().result, None);
        let result = ActionResult::success(uuid::Uuid::nil(), json!({"n": 1}));
        journal.put("op.1", kind, &result).unwrap();
        for running in [true, false] {
            assert_eq!(outcome(running), OrderOutcomeReply::Ended(result.clone()));
        }
        assert!(journal.outcome("../op", false).is_err());
    }

    #[test]
    fn stores_and_reads_results_by_order_and_refuses_bad_ids() {
        let dir = std::env::temp_dir().join(format!("orbit-journal-{}", std::process::id()));
        let journal = Journal::open(&dir).unwrap();
        assert!(journal.get("op.1").unwrap().is_none());
        let result = ActionResult::success(uuid::Uuid::nil(), json!({"n": 1}));
        journal.put("op.1", "ping", &result).unwrap();
        assert_eq!(
            journal.get("op.1").unwrap(),
            Some(Entry {
                kind: "ping".into(),
                result: Some(result)
            })
        );
        assert!(
            journal
                .put(
                    "../x",
                    "ping",
                    &ActionResult::failure(uuid::Uuid::nil(), "x")
                )
                .is_err()
        );
        assert_eq!(
            journal.get("../x").unwrap_err().kind(),
            std::io::ErrorKind::InvalidInput
        );
        assert_eq!(
            journal.recall("../x", "ping").unwrap_err().kind(),
            std::io::ErrorKind::InvalidInput
        );
        let mode = fs::metadata(&dir).unwrap().permissions();
        assert_eq!(
            std::os::unix::fs::PermissionsExt::mode(&mode) & 0o777,
            0o700
        );
        assert_eq!(journal.prune().unwrap(), 0);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_started_database_write_is_answered_as_interrupted_and_never_resumes() {
        let dir = tempfile::tempdir().unwrap();
        let journal = Journal::open(dir.path()).unwrap();
        let id = "op.database.write.0";
        assert_eq!(
            journal.recall(id, action::DATABASE_WRITE).unwrap(),
            Recall::New
        );
        journal.start(id, action::DATABASE_WRITE).unwrap();

        let Recall::Answer(answer) = journal.recall(id, action::DATABASE_WRITE).unwrap() else {
            panic!("a started database.write resumed");
        };
        assert!(!answer.ok);
        assert_eq!(
            answer.error_code.as_deref(),
            Some("database.write_outcome_unknown")
        );
        // The answer is stored, so every later delivery gets the same one.
        assert_eq!(
            journal.get(id).unwrap().unwrap().result.as_ref(),
            Some(&answer)
        );
        assert_eq!(
            journal.recall(id, action::DATABASE_WRITE).unwrap(),
            Recall::Answer(answer)
        );
    }

    #[test]
    fn a_started_ci_scaleset_run_is_answered_as_interrupted_and_never_replays() {
        let dir = tempfile::tempdir().unwrap();
        let journal = Journal::open(dir.path()).unwrap();
        let id = "op.ci.scaleset-run.0";
        assert!(at_most_once(action::CI_SCALESET_RUN));
        assert_eq!(
            journal.recall(id, action::CI_SCALESET_RUN).unwrap(),
            Recall::New
        );
        journal.start(id, action::CI_SCALESET_RUN).unwrap();

        let Recall::Answer(answer) = journal.recall(id, action::CI_SCALESET_RUN).unwrap() else {
            panic!("a started ci.scaleset_run resumed");
        };
        assert!(!answer.ok);
        assert_eq!(
            answer.error_code.as_deref(),
            Some("ci.scaleset_interrupted")
        );
        assert_eq!(
            journal.recall(id, action::CI_SCALESET_RUN).unwrap(),
            Recall::Answer(answer)
        );
    }

    #[test]
    fn a_started_macos_app_sign_is_fenced_as_interrupted_and_never_resumes() {
        let dir = tempfile::tempdir().unwrap();
        let journal = Journal::open(dir.path()).unwrap();
        let id = "op.macos.app-sign.0";
        assert!(at_most_once(action::MACOS_APP_SIGN));
        assert_eq!(
            journal.recall(id, action::MACOS_APP_SIGN).unwrap(),
            Recall::New
        );
        journal.start(id, action::MACOS_APP_SIGN).unwrap();

        let Recall::Answer(answer) = journal.recall(id, action::MACOS_APP_SIGN).unwrap() else {
            panic!("a started macos.app_sign resumed");
        };
        assert!(!answer.ok);
        assert_eq!(answer.error_code.as_deref(), Some("operation.interrupted"));
        assert_eq!(
            journal.recall(id, action::MACOS_APP_SIGN).unwrap(),
            Recall::Answer(answer)
        );
    }

    #[test]
    fn a_started_macos_ios_delivery_is_fenced_and_a_finished_one_replays_safely() {
        let dir = tempfile::tempdir().unwrap();
        let journal = Journal::open(dir.path()).unwrap();
        assert!(at_most_once(action::MACOS_IOS_DELIVERY));

        let id = "op.macos.ios-delivery.0";
        assert_eq!(
            journal.recall(id, action::MACOS_IOS_DELIVERY).unwrap(),
            Recall::New
        );
        journal.start(id, action::MACOS_IOS_DELIVERY).unwrap();
        let Recall::Answer(answer) = journal.recall(id, action::MACOS_IOS_DELIVERY).unwrap() else {
            panic!("a started macos.ios_delivery resumed");
        };
        assert!(!answer.ok);
        assert_eq!(answer.error_code.as_deref(), Some("operation.interrupted"));
        assert_eq!(
            journal.recall(id, action::MACOS_IOS_DELIVERY).unwrap(),
            Recall::Answer(answer)
        );

        let done_id = "op.macos.ios-delivery.1";
        let receipt = ActionResult::success(
            uuid::Uuid::new_v4(),
            serde_json::json!({"phase": "prepared", "build_number": "101"}),
        );
        journal.start(done_id, action::MACOS_IOS_DELIVERY).unwrap();
        journal
            .put(done_id, action::MACOS_IOS_DELIVERY, &receipt)
            .unwrap();
        assert_eq!(
            journal.recall(done_id, action::MACOS_IOS_DELIVERY).unwrap(),
            Recall::Answer(receipt)
        );
    }

    /// The Hub recalls a finished order with an expired probe that holds no params: the journal answers it, and an
    /// interrupted or unknown one never runs.
    #[tokio::test]
    async fn an_instance_exec_is_recalled_or_answered_interrupted_and_never_runs_twice() {
        let dir = tempfile::tempdir().unwrap();
        let journal = Journal::open(dir.path()).unwrap();
        let key = SealKey::generate();
        let probe = |id: &str| {
            Order::sealed(
                id.into(),
                action::INSTANCE_EXEC.into(),
                "n",
                &json!({}),
                chrono::Utc::now() - chrono::TimeDelta::minutes(1),
                &key.public(),
            )
            .unwrap()
        };
        let never = |_: ActionRequest| async { panic!("the command ran again") };
        let recalled = async |order: Order| {
            let recall = journal.recall(&order.id, &order.kind).unwrap();
            answer::<(), _, _>(&journal, "n", &key, &order, recall, never)
                .await
                .unwrap()
                .result
        };

        let done = ActionResult::success(uuid::Uuid::new_v4(), json!({"exit_code": 3}));
        journal
            .start("op.instance.exec.0", action::INSTANCE_EXEC)
            .unwrap();
        journal
            .put("op.instance.exec.0", action::INSTANCE_EXEC, &done)
            .unwrap();
        assert_eq!(recalled(probe("op.instance.exec.0")).await, done);

        journal
            .start("op.instance.exec.1", action::INSTANCE_EXEC)
            .unwrap();
        for _ in 0..2 {
            let interrupted = recalled(probe("op.instance.exec.1")).await;
            assert_eq!(
                interrupted.error_code.as_deref(),
                Some("instance.exec_interrupted")
            );
        }

        let unknown = recalled(probe("op.instance.exec.2")).await;
        assert!(!unknown.ok);
        assert!(journal.get("op.instance.exec.2").unwrap().is_none());
    }

    #[test]
    fn other_started_orders_resume_and_a_reused_id_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let journal = Journal::open(dir.path()).unwrap();
        journal.start("op.1", action::INSTANCE_SETUP).unwrap();
        assert!(!at_most_once(action::INSTANCE_SETUP));
        assert_eq!(
            journal.recall("op.1", action::INSTANCE_SETUP).unwrap(),
            Recall::Resume
        );
        let Recall::Answer(refused) = journal.recall("op.1", action::DATABASE_WRITE).unwrap()
        else {
            panic!("a reused id ran");
        };
        assert_eq!(
            refused.error.as_deref(),
            Some("order op.1 already ran as instance.setup; refused as database.write")
        );
        let ran = ActionResult::success(uuid::Uuid::nil(), json!({"ok": true}));
        journal.put("op.1", action::INSTANCE_SETUP, &ran).unwrap();
        assert_eq!(
            journal.recall("op.1", action::INSTANCE_SETUP).unwrap(),
            Recall::Answer(ran)
        );
    }

    fn sealed(id: &str, kind: &str, key: &SealKey) -> Order {
        Order::sealed(
            id.into(),
            kind.into(),
            "n",
            &json!({"sql": "UPDATE accounts SET balance = balance - 10"}),
            chrono::Utc::now() + chrono::TimeDelta::minutes(1),
            &key.public(),
        )
        .unwrap()
    }

    /// The agent stopped after the database committed a write and before the journal stored its result. The order comes
    /// back: it is answered `database.write_outcome_unknown` and the SQL never runs a second time.
    #[tokio::test]
    async fn a_redelivered_started_database_write_never_runs_again() {
        let dir = tempfile::tempdir().unwrap();
        let journal = Journal::open(dir.path()).unwrap();
        let key = SealKey::generate();
        let order = sealed("op.database.write.0", action::DATABASE_WRITE, &key);
        let runs = std::sync::atomic::AtomicUsize::new(0);
        let run = |request: ActionRequest| {
            runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async move { (ActionResult::success(request.id, json!({})), None::<()>) }
        };

        // The first delivery journals the start before it runs. Simulate the crash after the commit: the result
        // never reached the journal.
        journal.start(&order.id, &order.kind).unwrap();

        let recall = journal.recall(&order.id, &order.kind).unwrap();
        let answered = answer(&journal, "n", &key, &order, recall, run)
            .await
            .unwrap();
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(
            !answered.fresh,
            "an interrupted answer must not reuse the order's message id"
        );
        assert!(!answered.result.ok);
        assert_eq!(
            answered.result.error_code.as_deref(),
            Some("database.write_outcome_unknown")
        );
        // Each later delivery gets the same stored answer.
        let recall = journal.recall(&order.id, &order.kind).unwrap();
        let again = answer(&journal, "n", &key, &order, recall, run)
            .await
            .unwrap();
        assert_eq!(again.result, answered.result);
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    /// A first delivery runs and journals its result; a resumable order that started runs again to recover.
    #[tokio::test]
    async fn new_and_resumable_orders_run_and_journal_their_result() {
        let dir = tempfile::tempdir().unwrap();
        let journal = Journal::open(dir.path()).unwrap();
        let key = SealKey::generate();
        let run = |request: ActionRequest| async move {
            (
                ActionResult::success(request.id, json!({"ran": true})),
                None::<()>,
            )
        };

        let write = sealed("op.database.write.1", action::DATABASE_WRITE, &key);
        let recall = journal.recall(&write.id, &write.kind).unwrap();
        assert_eq!(recall, Recall::New);
        let ran = answer(&journal, "n", &key, &write, recall, run)
            .await
            .unwrap();
        assert!(ran.fresh && ran.result.ok);
        assert_eq!(
            journal.get(&write.id).unwrap().unwrap().result,
            Some(ran.result.clone())
        );
        let recall = journal.recall(&write.id, &write.kind).unwrap();
        assert_eq!(recall, Recall::Answer(ran.result));

        let setup = sealed("op.instance.setup.0", action::INSTANCE_SETUP, &key);
        journal.start(&setup.id, &setup.kind).unwrap();
        let recall = journal.recall(&setup.id, &setup.kind).unwrap();
        assert_eq!(recall, Recall::Resume);
        let resumed = answer(&journal, "n", &key, &setup, recall, run)
            .await
            .unwrap();
        assert!(resumed.fresh && resumed.result.ok);
    }

    #[test]
    fn corrupted_journal_entry_fails_recall_instead_of_returning_new() {
        let dir = tempfile::tempdir().unwrap();
        let journal = Journal::open(dir.path()).unwrap();
        let id = "op.database.write.corrupt";
        fs::write(dir.path().join(format!("{id}.json")), b"{truncated").unwrap();

        let get_err = journal.get(id).unwrap_err();
        assert_eq!(get_err.kind(), std::io::ErrorKind::InvalidData);
        let recall_err = journal.recall(id, action::DATABASE_WRITE).unwrap_err();
        assert_eq!(recall_err.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn unreadable_journal_entry_fails_recall_instead_of_returning_new() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let journal = Journal::open(dir.path()).unwrap();

        // A directory at the entry path causes an I/O error even when tests run as root.
        let dir_id = "op.database.write.dir";
        fs::create_dir(dir.path().join(format!("{dir_id}.json"))).unwrap();
        let dir_get_err = journal.get(dir_id).unwrap_err();
        assert_ne!(dir_get_err.kind(), std::io::ErrorKind::NotFound);
        let dir_recall_err = journal.recall(dir_id, action::DATABASE_WRITE).unwrap_err();
        assert_ne!(dir_recall_err.kind(), std::io::ErrorKind::NotFound);

        // When not running as root, a mode-000 file also reproduces EACCES directly.
        // SAFETY: `geteuid` has no preconditions.
        if unsafe { libc::geteuid() } != 0 {
            let perm_id = "op.database.write.unreadable";
            journal.start(perm_id, action::DATABASE_WRITE).unwrap();
            let path = dir.path().join(format!("{perm_id}.json"));
            fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();

            let perm_get_err = journal.get(perm_id).unwrap_err();
            assert_eq!(perm_get_err.kind(), std::io::ErrorKind::PermissionDenied);
            let perm_recall_err = journal.recall(perm_id, action::DATABASE_WRITE).unwrap_err();
            assert_eq!(perm_recall_err.kind(), std::io::ErrorKind::PermissionDenied);

            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        }
    }
}
