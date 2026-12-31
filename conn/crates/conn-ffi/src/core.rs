//! [`ConnCore`] lifecycle, event pump, thread actions, and [`CoreListener`] foreign callback trait.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use conn_client::commands::{SECRETS_ANSWER_REQUEST, WorkspaceStrategyChoice};
use conn_client::{ClientEvent, Connection, ServerConfig, StartOptions};
use conn_contract::{
    OrchestrationV2Command, OrchestrationV2ThreadLaunchResult, OrchestrationV2ThreadProjection,
    OrchestrationV2ThreadStreamItem,
};
use conn_state::providers::ServerConfigState;
use conn_state::{ShellState, ThreadState, thread_running_work};
use serde_json::json;
use tokio::sync::{mpsc, oneshot, watch};
use tracing::warn;

use crate::coalesce::SnapshotCoalescer;
use crate::composer::{FfiComposerFile, FfiComposerLimits, FfiComposerTarget};
use crate::model_picker::{
    FfiDraftModel, FfiModelPicker, FfiModelPickerTarget, FfiModelSave, PickerInput, PickerThread,
    SaveDecision, build_model_picker, model_to_save,
};
use crate::types::{
    FfiApprovalDecision, FfiConnectionStatus, FfiCredential, FfiError, FfiSavedSession,
    FfiSendMode, FfiShellSnapshot, FfiThreadAppend, FfiThreadSnapshot, FfiTimelineEntry,
    FfiUserInputSubmission, ThreadSnapshotMeta, build_shell_snapshot, build_thread_snapshot,
};
use conn_state::thread_models::{
    WORKSPACE_SCAN_RETRY_COOLDOWN_MS, WorkspaceScanState, fail_workspace_scan, plan_workspace_scan,
    workspace_scan_refreshed, workspace_snapshot, workspace_snapshot_pending,
};

const TAG_SUBSCRIBE_SHELL: &str = "orchestration.subscribeShell";
const TAG_SUBSCRIBE_THREAD: &str = "orchestration.subscribeThread";
const TAG_LAUNCH_THREAD: &str = "orchestration.launchThread";
const TAG_ENSURE_SCRATCH: &str = "projects.ensureScratch";
const TAG_REFRESH_PROVIDERS: &str = "server.refreshProviders";
/// How long the kept set waits after a shell change, so a burst of changes ranks once.
const KEPT_DEBOUNCE: Duration = Duration::from_millis(1000);
/// Events the pump handles before it looks at controls again, so an `OpenThread` or a send never
/// waits for a whole backlog to drain.
const MAX_EVENTS_PER_DRAIN: usize = 64;
/// The thread engine's database in a pairing's cache directory.
pub(crate) const LOCAL_DATABASE: &str = "conn-local-v1.sqlite3";

/// Foreign callback listener implemented in Swift to receive state updates from [`ConnCore`].
///
/// Every method is called with no internal locks held. Shell and thread snapshot callbacks are
/// coalesced to at most one call per 50 ms window per channel, always flushing the latest state.
#[uniffi::export(with_foreign)]
pub trait CoreListener: Send + Sync {
    fn on_status(&self, status: FfiConnectionStatus);
    /// A bearer to store, with the server it belongs to. Fires after a pairing exchange, and at
    /// the start of an Orbit connection that reuses a saved bearer.
    fn on_bearer_issued(&self, session: FfiSavedSession);
    fn on_shell(&self, snapshot: FfiShellSnapshot);
    fn on_thread(&self, snapshot: FfiThreadSnapshot);
    /// Only a streaming entry's text grew since the thread's last publication. Same order and
    /// cadence as [`Self::on_thread`].
    fn on_thread_append(&self, append: FfiThreadAppend);
    fn on_error(&self, message: String);
    /// The server's providers or settings changed; re-read [`ConnCore::model_picker`].
    fn on_providers_changed(&self);
    /// The thread's stream reported `thread.deleted`; its composer draft can go.
    fn on_thread_deleted(&self, thread_id: String);
}

#[derive(Clone, Debug, Default)]
struct ThreadRunMeta {
    working: bool,
    active_run_id: Option<String>,
}

struct LaunchDefaults {
    model_selection: conn_contract::ModelSelection,
    runtime_mode: String,
    interaction_mode: String,
}

/// A workspace scan to send (`server.refreshProviders` for one provider and cwd).
struct WorkspaceScanRequest {
    instance_id: String,
    cwd: String,
    requested_at_ms: i64,
    /// The provider as held when the scan was asked for.
    before: Option<Box<conn_contract::ServerProvidersItemItem>>,
}

/// [`PumpState::plan_workspace_scan`]'s answer.
struct WorkspaceScanStep {
    request: Option<WorkspaceScanRequest>,
    /// While the server still discovers, ask again at this time.
    recheck_at_ms: Option<i64>,
}

fn now_epoch_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| {
            i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
        })
}

/// Only one page or direct navigation may mutate an open thread at a time.
enum History {
    Older,
    Newer,
    Seek {
        entry_id: Option<String>,
        request_id: String,
    },
}

impl History {
    fn finish(
        &self,
        engine: &mut conn_cache::Engine,
        id: &str,
        window: Option<conn_cache::Window>,
    ) -> bool {
        match self {
            Self::Older => {
                engine.finish_older(id, window) > 0
                    || engine
                        .thread(id)
                        .is_some_and(|state| !state.has_more_history)
            }
            Self::Newer => {
                engine.finish_newer(id, window) > 0
                    || engine
                        .thread(id)
                        .is_some_and(|state| !state.has_newer_history)
            }
            Self::Seek { .. } => engine.finish_seek(id, window),
        }
    }
}

enum PumpControl {
    BeginOlderPage(oneshot::Sender<Option<conn_state::OlderPageRequest>>),
    FinishOlderPage(
        conn_state::OlderPageRequest,
        Option<conn_contract::OrchestrationV2OlderSettledThreadsPage>,
    ),
    /// The device database is open: the engine and the image reader on it.
    EnableEngine {
        engine: Box<conn_cache::Engine>,
        reader: Arc<crate::OfflineReader>,
        follow_inventory: bool,
    },
    OpenThread(String),
    /// The session learned which environment this core serves.
    NameEnvironment(String),
    /// The session's Hub Project identity changed: `None` once it was withdrawn.
    HubFilings(Option<Arc<conn_state::HubFilings>>),
    /// The window [`conn_cache::Engine::open_thread`] read from the device.
    FinishOpen {
        ticket: u64,
        thread_id: String,
        window: Option<conn_cache::Window>,
        read_ms: f64,
    },
    CloseThread(String),
    /// The app could not apply an append: it needs the open thread's full snapshot.
    ResyncThread(String),
    LoadHistory(String, History),
    HistoryAnchor(String, Option<String>),
    FinishHistory {
        thread_id: String,
        ticket: u64,
        window: Option<conn_cache::Window>,
    },
    /// Saves the thread list for the next launch now (the app goes to the background).
    SaveShell(oneshot::Sender<()>),
    /// Every reply on its way, by thread, from the outbox's delivery task, and where to report
    /// the message ids the threads' own rows show.
    Outbox {
        rows: HashMap<String, Vec<crate::outbox::FfiOutboxRow>>,
        echoed: mpsc::UnboundedSender<(String, Vec<String>)>,
    },
    /// A queued run's files as the thread knows them; `None` once it left the queue.
    QueuedAttachments {
        thread_id: String,
        run_id: String,
        reply: oneshot::Sender<Option<Vec<conn_contract::ChatAttachment>>>,
    },
    ResolveLaunchDefaults {
        project_id: String,
        selection: Option<FfiDraftModel>,
        reply: oneshot::Sender<Result<LaunchDefaults, FfiError>>,
    },
    ApplyLaunchedThread {
        thread_id: String,
        projection: Box<Option<OrchestrationV2ThreadProjection>>,
        sequence: Option<i64>,
        reply: oneshot::Sender<()>,
    },
    ThreadDetails {
        thread_id: String,
        reply: oneshot::Sender<crate::details::FfiThreadDetails>,
    },
    ActiveRemoteChildren(oneshot::Sender<Vec<String>>),
    ModelPicker {
        target: FfiModelPickerTarget,
        query: String,
        toggled: Vec<String>,
        pending: Option<(String, String)>,
        reply: oneshot::Sender<FfiModelPicker>,
    },
    ModelSave {
        target: FfiModelPickerTarget,
        instance_id: String,
        model: String,
        changes: std::collections::HashMap<String, String>,
        reply: oneshot::Sender<SaveDecision>,
    },
    #[cfg(test)]
    Stats(oneshot::Sender<PumpStats>),
    PlanWorkspaceScan {
        target: FfiModelPickerTarget,
        now_ms: i64,
        reply: oneshot::Sender<WorkspaceScanStep>,
    },
    FinishWorkspaceScan {
        scan: WorkspaceScanRequest,
        /// When to plan again while the server still discovers.
        reply: oneshot::Sender<Option<i64>>,
        /// The provider as the server's reply lists it; `None` when the scan failed.
        after: Option<Box<conn_contract::ServerProvidersItemItem>>,
        now_ms: i64,
    },
    Shutdown,
}

/// UniFFI handle to a running `conn-server` connection, state reducer, and Tokio runtime handle.
#[derive(uniffi::Object)]
pub struct ConnCore {
    runtime_handle: tokio::runtime::Handle,
    server_url: String,
    connection: Connection,
    ctrl_tx: mpsc::UnboundedSender<PumpControl>,
    /// Tracks whether each known thread currently has an active run and its `active_run_id`,
    /// so [`Self::send_message`] chooses `start_immediately` / `queue_after_active` /
    /// `steer_active` without blocking the pump task.
    thread_runs: Arc<RwLock<HashMap<String, ThreadRunMeta>>>,
    shell_watch: watch::Receiver<Option<FfiShellSnapshot>>,
    /// The shell behind the last published snapshot, for the inbox's cross-environment roll-up.
    roll_up_watch: watch::Receiver<Option<Arc<ShellState>>>,
    status_watch: watch::Receiver<FfiConnectionStatus>,
    limits: watch::Receiver<FfiComposerLimits>,
    pub(crate) uploads: conn_client::uploads::Uploads,
    image_reader: RwLock<std::sync::Weak<crate::OfflineReader>>,
    disconnected: Arc<AtomicBool>,
    started_with_bearer: bool,
    /// The pairing's device outbox, once [`Self::prepare_offline`] opened its database.
    durable: RwLock<Option<crate::outbox::Durable>>,
}

impl fmt::Debug for ConnCore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnCore")
            .field("connection", &self.connection)
            .field("disconnected", &self.disconnected.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl Drop for ConnCore {
    fn drop(&mut self) {
        self.disconnect();
    }
}

impl ConnCore {
    /// Returns the active wire transport (`ws-v2-json`, `ws-v3-binary`, or `quic-v3`)
    /// negotiated by the underlying `conn-client` connection.
    #[must_use]
    pub fn active_transport(&self) -> conn_proto::TransportKind {
        self.connection.active_transport()
    }

    /// A session without a cache directory follows only explicitly opened threads.
    /// No device database, background inventory subscriptions or durable outbox.
    pub(crate) async fn prepare_transient(
        &self,
        identity: String,
    ) -> Result<Arc<crate::OfflineReader>, FfiError> {
        let connection = self.connection.clone();
        let engine = self
            .runtime_handle
            .spawn(async move {
                conn_cache::Engine::open_in_memory(
                    &identity,
                    connection,
                    conn_cache::Settings::default(),
                )
                .await
            })
            .await
            .map_err(|_| FfiError::Closed)?
            .map_err(|_| FfiError::Connection {
                message: "Could not open the live conversation.".into(),
            })?;
        self.enable_engine(engine, false)
    }

    fn enable_engine(
        &self,
        engine: conn_cache::Engine,
        follow_inventory: bool,
    ) -> Result<Arc<crate::OfflineReader>, FfiError> {
        let reader = crate::OfflineReader::new(engine.images(), self.connection.clone());
        self.ctrl_tx
            .send(PumpControl::EnableEngine {
                engine: Box::new(engine),
                reader: reader.clone(),
                follow_inventory,
            })
            .map_err(|_| FfiError::Closed)?;
        *self
            .image_reader
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::downgrade(&reader);
        Ok(reader)
    }

    fn durable(&self) -> Option<crate::outbox::Durable> {
        self.durable
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Saves a reply in the outbox, with private copies of its files, and wakes the delivery
    /// task. The ids come from the draft's idempotency key, so a resubmit of the same draft is
    /// the same message.
    async fn enqueue_reply(
        &self,
        durable: &crate::outbox::Durable,
        thread_id: &str,
        mode: FfiSendMode,
        key: &str,
        text: &str,
        files: &[FfiComposerFile],
    ) -> Result<(), FfiError> {
        let message_id = format!("message-{key}");
        let saved = |err: String| FfiError::InvalidInput {
            message: format!("Could not save the message on this device: {err}"),
        };
        // Held from before its folder exists until its row is saved or the folder removed, so
        // the delivery task's sweep cannot delete the copies in between.
        let _saving = durable.saving.hold(&message_id);
        // Always keep private local copies before acknowledging the reply so disconnects after
        // enqueue, restarts, and 24-hour pending-upload expiry can always re-upload from disk.
        let kept = crate::outbox::keep_files(&durable.files_dir, &message_id, files)
            .map_err(|err| saved(err.to_string()))?;
        // Associate any finished, non-stale eager uploads transiently by durable local file path
        // before committing so the delivery task can reuse them without re-uploading, while
        // leaving `self.uploads` intact if saving the row fails.
        let mut bound_paths = Vec::new();
        for (picked, kept_file) in files.iter().zip(&kept) {
            if let conn_cache::OutboxFile::Local { path, .. } = kept_file
                && let Some((attachment, uploaded_at)) = self.uploads.ready_attachment(&picked.id)
            {
                durable
                    .ready_uploads
                    .bind(path.clone(), attachment, uploaded_at);
                bound_paths.push(path.clone());
            }
        }
        let message = conn_cache::NewMessage {
            thread_id: thread_id.to_owned(),
            text: text.to_owned(),
            files: kept,
            intent: match mode {
                FfiSendMode::Auto => conn_cache::SendIntent::Auto,
                FfiSendMode::Queue => conn_cache::SendIntent::Queue,
                FfiSendMode::Steer => conn_cache::SendIntent::Steer,
            },
            ids: Some((key.to_owned(), message_id.clone())),
        };
        let outbox = durable.outbox.clone();
        let id = message_id.clone();
        let result = self
            .runtime_handle
            .spawn(async move {
                match outbox.enqueue(message).await {
                    Ok(_) => Ok(()),
                    // The same draft submitted again is already saved.
                    Err(err) => match outbox.list().await {
                        Ok(entries) if entries.iter().any(|e| e.message_id == id) => Ok(()),
                        _ => Err(err.to_string()),
                    },
                }
            })
            .await
            .map_err(|_| FfiError::Closed)?;
        if let Err(err) = result {
            durable.ready_uploads.remove_many(&bound_paths);
            let _ = std::fs::remove_dir_all(durable.files_dir.join(&message_id));
            return Err(saved(err));
        }
        // Forget picker uploads without deleting pending server copies; eligible finished ones
        // were bound transiently above for reuse on actual delivery while still fresh.
        let ids: Vec<String> = files.iter().map(|file| file.id.clone()).collect();
        self.uploads.forget(&ids);
        durable.nudge.notify_one();
        Ok(())
    }

    /// Starts the pairing's outbox on the device database `engine` uses, once.
    fn start_outbox(
        &self,
        engine: &conn_cache::Engine,
        identity: &str,
        directory: &std::path::Path,
    ) {
        let mut slot = self
            .durable
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if slot.is_some() {
            return;
        }
        let durable = crate::outbox::Durable {
            outbox: engine.outbox(identity),
            files_dir: directory.join("outbox-files"),
            nudge: Arc::new(tokio::sync::Notify::new()),
            saving: crate::outbox::Saving::default(),
            ready_uploads: crate::outbox::ReadyUploads::default(),
        };
        let (rows_tx, mut rows_rx) = mpsc::unbounded_channel();
        let (echoed_tx, echoed_rx) = mpsc::unbounded_channel();
        let runs = self.thread_runs.clone();
        let live = crate::outbox::Live {
            connection: self.connection.clone(),
            uploads: self.uploads.clone(),
            status: self.status_watch.clone(),
            disconnected: Arc::clone(&self.disconnected),
            turn: Arc::new(move |thread: &str| {
                let meta = runs
                    .read()
                    .ok()
                    .and_then(|map| map.get(thread).cloned())
                    .unwrap_or_default();
                conn_cache::TurnState {
                    working: meta.working,
                    active_run_id: meta.active_run_id,
                }
            }),
            rows: rows_tx,
            echoed: echoed_rx,
        };
        let ctrl = self.ctrl_tx.clone();
        self.runtime_handle.spawn(async move {
            while let Some(rows) = rows_rx.recv().await {
                if ctrl
                    .send(PumpControl::Outbox {
                        rows,
                        echoed: echoed_tx.clone(),
                    })
                    .is_err()
                {
                    return;
                }
            }
        });
        self.runtime_handle
            .spawn(crate::outbox::run(durable.clone(), live));
        *slot = Some(durable);
    }

    async fn change_outbox(
        &self,
        change: impl FnOnce(
            conn_cache::Outbox,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<(), conn_cache::OutboxError>> + Send>,
        >,
    ) -> Result<(), FfiError> {
        let durable = self.durable().ok_or(FfiError::Closed)?;
        let outbox = durable.outbox.clone();
        let result = self
            .runtime_handle
            .spawn(change(outbox))
            .await
            .map_err(|_| FfiError::Closed)?;
        durable.nudge.notify_one();
        result.map_err(|err| FfiError::InvalidInput {
            message: err.to_string(),
        })
    }

    async fn model_save(
        &self,
        target: FfiModelPickerTarget,
        instance_id: String,
        model: String,
        changes: HashMap<String, String>,
    ) -> Result<SaveDecision, FfiError> {
        self.ensure_connected()?;
        let (reply, rx) = oneshot::channel();
        self.ctrl_tx
            .send(PumpControl::ModelSave {
                target,
                instance_id,
                model,
                changes,
                reply,
            })
            .map_err(|_| FfiError::Closed)?;
        rx.await.map_err(|_| FfiError::Closed)
    }

    async fn launch_with_files(
        &self,
        project_id: String,
        selection: Option<FfiDraftModel>,
        text: String,
        key: &str,
        attachments: &[conn_contract::ChatAttachment],
    ) -> Result<String, FfiError> {
        self.ensure_connected()?;

        let (defaults_tx, defaults_rx) = oneshot::channel();
        self.ctrl_tx
            .send(PumpControl::ResolveLaunchDefaults {
                project_id: project_id.clone(),
                selection,
                reply: defaults_tx,
            })
            .map_err(|_| FfiError::Closed)?;
        let defaults = defaults_rx.await.map_err(|_| FfiError::Closed)??;

        let thread_id = format!("thread-{key}");
        let mut payload = conn_client::commands::launch_thread_payload(
            &thread_id,
            &project_id,
            &text,
            attachments,
            conn_contract::to_json(&defaults.model_selection),
            &defaults.runtime_mode,
            &defaults.interaction_mode,
            WorkspaceStrategyChoice::Local,
        );

        payload["commandId"] = key.into();
        payload["initialMessage"]["messageId"] = format!("message-{key}").into();
        let value = self.call_json(TAG_LAUNCH_THREAD, payload).await?;
        let parsed = conn_contract::from_json::<OrchestrationV2ThreadLaunchResult>(value.clone());
        let (final_thread_id, projection, sequence) = match parsed {
            Ok(res) => (res.thread_id, Some(res.projection), res.sequence),
            Err(_) => {
                let fallback_id = value
                    .get("threadId")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(&thread_id)
                    .to_owned();
                (fallback_id, None, None)
            }
        };

        let (apply_tx, apply_rx) = oneshot::channel();
        self.ctrl_tx
            .send(PumpControl::ApplyLaunchedThread {
                thread_id: final_thread_id.clone(),
                projection: Box::new(projection),
                sequence,
                reply: apply_tx,
            })
            .map_err(|_| FfiError::Closed)?;
        let _ = apply_rx.await;

        Ok(final_thread_id)
    }

    async fn send_with_files(
        &self,
        thread_id: String,
        text: String,
        mode: FfiSendMode,
        key: Option<&str>,
        attachments: &[conn_contract::ChatAttachment],
    ) -> Result<(), FfiError> {
        self.ensure_connected()?;
        let meta = self.thread_run_meta(&thread_id);
        let steer_target = if meta.working && mode == FfiSendMode::Steer {
            meta.active_run_id.as_deref()
        } else {
            None
        };
        let mut command = conn_client::commands::send_message(
            &thread_id,
            &text,
            attachments,
            meta.working,
            steer_target,
        )
        .map_err(|err| map_build_error("message.dispatch", err))?;
        if let Some(key) = key
            && let OrchestrationV2Command::MessageDispatch(ref mut dispatch) = command
        {
            dispatch.command_id = key.into();
            dispatch.message_id = format!("message-{key}");
        }
        self.dispatch_command(command).await
    }

    pub(crate) fn published_shell(&self) -> Option<FfiShellSnapshot> {
        self.shell_watch.borrow().clone()
    }

    pub(crate) fn roll_up_shell(&self) -> Option<Arc<ShellState>> {
        self.roll_up_watch.borrow().clone()
    }

    /// Start both drains synchronously, before Swift yields to suspension.
    pub(crate) fn pause(&self) -> [oneshot::Receiver<()>; 2] {
        let (saved, receipt) = oneshot::channel();
        let _ = self.ctrl_tx.send(PumpControl::SaveShell(saved));
        [self.connection.pause(), receipt]
    }

    pub(crate) fn resume(&self) {
        self.connection.resume();
    }

    /// Starts a connection. `orbit_server_id` marks an Orbit session: its bearers are reported
    /// with that id, and a rejected bearer ends it so the session can re-pair through Orbit.
    pub(crate) fn start(
        server_url: String,
        credential: FfiCredential,
        listener: Arc<dyn CoreListener>,
        orbit_server_id: Option<String>,
    ) -> Result<Arc<Self>, FfiError> {
        Self::start_checked(
            server_url,
            credential,
            listener,
            orbit_server_id.clone(),
            orbit_server_id,
        )
    }

    /// [`Self::start`], sending the bearer only to a server whose descriptor names
    /// `expected_environment` (a manual server's saved identity).
    pub(crate) fn start_checked(
        server_url: String,
        credential: FfiCredential,
        listener: Arc<dyn CoreListener>,
        orbit_server_id: Option<String>,
        expected_environment: Option<String>,
    ) -> Result<Arc<Self>, FfiError> {
        let http_base_url = parse_server_url(&server_url)?;
        let runtime_handle = crate::shared_runtime()?.handle().clone();
        let normalized_url = http_base_url.to_string();
        let started_with_bearer = matches!(credential, FfiCredential::Bearer { .. });
        let reused_session = match (&credential, &orbit_server_id) {
            (FfiCredential::Bearer { token }, Some(id)) => Some(FfiSavedSession {
                server_url: normalized_url.clone(),
                bearer: token.clone(),
                orbit_server_id: Some(id.clone()),
                orbit_instance_id: None,
                environment_id: Some(id.clone()),
            }),
            _ => None,
        };
        let config = ServerConfig {
            http_base_url,
            credential: credential.into(),
        };
        // An Orbit session can re-pair through the Hub, so a rejected bearer ends it.
        let (connection, events_rx) = Connection::start_with_options(
            config,
            &runtime_handle,
            StartOptions {
                stop_on_auth_rejection: orbit_server_id.is_some(),
                expected_environment,
                ..StartOptions::default()
            },
        );
        connection.subscribe_shell_with_idle_subagents();
        connection.subscribe_server_config();

        let (ctrl_tx, ctrl_rx) = mpsc::unbounded_channel();
        let thread_runs = Arc::new(RwLock::new(HashMap::new()));
        let (shell_watch_tx, shell_watch) = watch::channel(None);
        let (roll_up_tx, roll_up_watch) = watch::channel(None);
        let (status_watch_tx, status_watch) = watch::channel(FfiConnectionStatus::Connecting);

        let (limits_tx, limits) = watch::channel(FfiComposerLimits::default());
        runtime_handle.spawn(run_pump(
            connection.clone(),
            events_rx,
            (ctrl_rx, ctrl_tx.clone()),
            listener,
            Arc::clone(&thread_runs),
            (shell_watch_tx, roll_up_tx, status_watch_tx, limits_tx),
            SessionIdentity {
                server_url: normalized_url.clone(),
                orbit_server_id,
                reused_session,
            },
        ));

        Ok(Arc::new(Self {
            runtime_handle,
            server_url: normalized_url,
            uploads: conn_client::uploads::Uploads::new(connection.clone()),
            connection,
            ctrl_tx,
            thread_runs,
            shell_watch,
            roll_up_watch,
            status_watch,
            limits,
            image_reader: Default::default(),
            disconnected: Arc::new(AtomicBool::new(false)),
            started_with_bearer,
            durable: RwLock::new(None),
        }))
    }

    /// True once the server refused this connection's bearer at the WebSocket handshake.
    pub(crate) fn auth_rejected(&self) -> bool {
        self.connection.auth_rejected()
    }

    /// Names the environment this core serves, for the roll-ups its shell computes alone.
    pub(crate) fn name_environment(&self, environment_id: String) {
        let _ = self
            .ctrl_tx
            .send(PumpControl::NameEnvironment(environment_id));
    }

    /// Resolves this core's threads with the session's Hub Project identity from now on.
    pub(crate) fn set_hub_filings(&self, hub: Option<Arc<conn_state::HubFilings>>) {
        let _ = self.ctrl_tx.send(PumpControl::HubFilings(hub));
    }

    /// True when another environment answered at this server's address (the bearer wasn't sent).
    pub(crate) fn identity_changed(&self) -> bool {
        self.connection.identity_mismatch().is_some()
    }

    /// True when this connection started from a saved bearer rather than a pairing code.
    pub(crate) fn reused_bearer(&self) -> bool {
        self.started_with_bearer
    }

    fn thread_run_meta(&self, thread_id: &str) -> ThreadRunMeta {
        self.thread_runs
            .read()
            .ok()
            .and_then(|map| map.get(thread_id).cloned())
            .unwrap_or_default()
    }

    fn ensure_connected(&self) -> Result<(), FfiError> {
        if self.disconnected.load(Ordering::Acquire) {
            Err(FfiError::Closed)
        } else {
            Ok(())
        }
    }

    /// Sends a queue control's request.
    async fn send_queue_request(
        &self,
        request: &conn_state::QueueRequest,
    ) -> Result<serde_json::Value, FfiError> {
        match crate::queued::queue_call(request)
            .map_err(|err| map_build_error("queue request", err))?
        {
            crate::queued::QueueCall::Command(command) => {
                self.dispatch_command(command).await?;
                Ok(serde_json::Value::Null)
            }
            crate::queued::QueueCall::Rpc(method, payload) => self.call_json(method, payload).await,
        }
    }

    async fn dispatch_command(&self, command: OrchestrationV2Command) -> Result<(), FfiError> {
        self.ensure_connected()?;
        let connection = self.connection.clone();
        self.runtime_handle
            .spawn(async move { connection.dispatch_command(command).await })
            .await
            .map_err(|_| FfiError::Closed)?
            .map(|_| ())
            .map_err(FfiError::from)
    }

    pub(crate) async fn call_json(
        &self,
        tag: &'static str,
        payload: serde_json::Value,
    ) -> Result<serde_json::Value, FfiError> {
        self.ensure_connected()?;
        let connection = self.connection.clone();
        self.runtime_handle
            .spawn(async move { connection.call_json(tag, payload).await })
            .await
            .map_err(|_| FfiError::Closed)?
            .map_err(FfiError::from)
    }

    /// Waits for `orchestration.subscribeShell` to synchronize and returns the project id whose
    /// `workspace_root` matches `preferred_workspace_root` (e.g. `"/srv/workspace"`), falling back
    /// to the first non-archived project if any exist.
    pub(crate) async fn wait_for_project(
        &self,
        preferred_workspace_root: &str,
        timeout: Duration,
    ) -> Result<String, FfiError> {
        self.ensure_connected()?;
        let mut shell_rx = self.shell_watch.clone();
        let mut status_rx = self.status_watch.clone();
        let preferred = preferred_workspace_root.trim_end_matches('/').to_owned();

        self.runtime_handle
            .spawn(async move {
                let deadline = tokio::time::Instant::now() + timeout;
                loop {
                    if let FfiConnectionStatus::Failed { message } = status_rx.borrow().clone() {
                        return Err(FfiError::Connection { message });
                    }
                    if let Some(shell) = shell_rx.borrow().clone()
                        && shell.synchronized
                    {
                        if let Some(project) = shell.projects.iter().find(|p| {
                            p.workspace_root.trim_end_matches('/') == preferred
                        }) {
                            return Ok(project.id.clone());
                        }
                        if let Some(first) = shell.projects.first() {
                            return Ok(first.id.clone());
                        }
                    }

                    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                    if remaining.is_zero() {
                        return Err(FfiError::Connection {
                            message: "timed out waiting for server project catalog".to_owned(),
                        });
                    }

                    tokio::select! {
                        res = tokio::time::timeout(remaining, shell_rx.changed()) => {
                            match res {
                                Ok(Ok(())) => {}
                                Ok(Err(_)) => return Err(FfiError::Closed),
                                Err(_) => {
                                    return Err(FfiError::Connection {
                                        message: "timed out waiting for server project catalog".to_owned(),
                                    });
                                }
                            }
                        }
                        res = status_rx.changed() => {
                            if res.is_err() {
                                return Err(FfiError::Closed);
                            }
                        }
                    }
                }
            })
            .await
            .map_err(|_| FfiError::Closed)?
    }
}

fn map_build_error(what: &str, err: serde_json::Error) -> FfiError {
    FfiError::Rpc {
        message: format!("failed to build {what} command: {err}"),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum FfiPullRequestOperation {
    List,
    Detail,
    Activity,
    SubmitReview,
    Diff,
    ListStats,
    Checks,
    /// `pullRequests.diffFileContents`: one file's expanded diff on an exact comparison.
    DiffFileContents,
}

impl FfiPullRequestOperation {
    /// Diff reads and review submission must name the exact comparison the caller shows.
    fn requires_revision_pair(self) -> bool {
        matches!(
            self,
            Self::Diff | Self::DiffFileContents | Self::SubmitReview
        )
    }
}

/// Refuses `payload` unless it names a full `baseSha` and `headSha` pair: both present, each a
/// 40- or 64-character lowercase hex commit id. Conn Server (#590) accepts both-or-neither and
/// shorter SHAs; the iPhone review never sends an unpinned or abbreviated comparison.
fn require_revision_pair(payload: &serde_json::Value) -> Result<(), FfiError> {
    let sha = |key: &str| -> Result<(), FfiError> {
        match payload.get(key) {
            Some(serde_json::Value::String(sha)) if crate::review_coordinates::is_full_sha(sha) => {
                Ok(())
            }
            Some(serde_json::Value::String(_)) => Err(FfiError::InvalidInput {
                message: format!(
                    "{key} must be a full 40- or 64-character lowercase hex commit SHA"
                ),
            }),
            _ => Err(FfiError::InvalidInput {
                message: format!("{key} is required: baseSha and headSha must be sent together"),
            }),
        }
    };
    if !payload.is_object() {
        return Err(FfiError::InvalidInput {
            message: "the pull request input must be an object".into(),
        });
    }
    sha("baseSha")?;
    sha("headSha")
}

#[uniffi::export]
impl ConnCore {
    /// Reads one server-owned settled cursor without blocking incoming shell changes.
    pub async fn load_older_settled(&self) -> Result<(), FfiError> {
        self.ensure_connected()?;
        let tx = self.ctrl_tx.clone();
        let connection = self.connection.clone();
        self.runtime_handle
            .spawn(async move {
                let (reply, rx) = oneshot::channel();
                tx.send(PumpControl::BeginOlderPage(reply))
                    .map_err(|_| FfiError::Closed)?;
                let Some(request) = rx.await.map_err(|_| FfiError::Closed)? else {
                    return Ok(());
                };
                let result = connection
                    .call::<_, conn_contract::OrchestrationV2OlderSettledThreadsPage>(
                        "orchestration.getOlderSettledThreads",
                        &request.payload(),
                    )
                    .await;
                let (page, outcome) = match result {
                    Ok(page) => (Some(page), Ok(())),
                    Err(error) => (None, Err(FfiError::from(error))),
                };
                tx.send(PumpControl::FinishOlderPage(request, page))
                    .map_err(|_| FfiError::Closed)?;
                outcome
            })
            .await
            .map_err(|_| FfiError::Closed)?
    }

    /// Runs a pull request operation on this environment's authenticated connection.
    pub async fn pull_request(
        &self,
        operation: FfiPullRequestOperation,
        input: String,
    ) -> Result<String, FfiError> {
        let payload: serde_json::Value =
            serde_json::from_str(&input).map_err(|error| FfiError::InvalidInput {
                message: error.to_string(),
            })?;
        if operation.requires_revision_pair() {
            require_revision_pair(&payload)?;
        }
        let tag = match operation {
            FfiPullRequestOperation::Diff => {
                self.ensure_connected()?;
                return Ok(self
                    .connection
                    .pull_request_diff(payload)
                    .await?
                    .to_string());
            }
            FfiPullRequestOperation::Checks => "pullRequests.checks",
            FfiPullRequestOperation::ListStats => "pullRequests.listStats",
            FfiPullRequestOperation::List => "pullRequests.list",
            FfiPullRequestOperation::Detail => "pullRequests.detail",
            FfiPullRequestOperation::Activity => "pullRequests.activity",
            FfiPullRequestOperation::SubmitReview => "pullRequests.submitReview",
            FfiPullRequestOperation::DiffFileContents => "pullRequests.diffFileContents",
        };
        Ok(self.call_json(tag, payload).await?.to_string())
    }

    /// Connects to `server_url` with `credential`, subscribes to `orchestration.subscribeShell`,
    /// and starts pumping state snapshots to `listener`.
    ///
    /// # Errors
    ///
    /// Returns [`FfiError::InvalidUrl`] if `server_url` is not a valid `http` or `https` URL,
    /// or [`FfiError::Connection`] if the background Tokio runtime cannot be created.
    #[uniffi::constructor]
    pub fn connect(
        server_url: String,
        credential: FfiCredential,
        listener: Arc<dyn CoreListener>,
    ) -> Result<Arc<Self>, FfiError> {
        Self::start(server_url, credential, listener, None)
    }

    /// Opens this pairing's device database (the thread engine's) on the connection runtime.
    /// `identity` names the server the database belongs to (its Orbit server id or environment
    /// id), not its URL: another server at the same URL must not read this one's threads.
    pub async fn prepare_offline(
        &self,
        directory: String,
        identity: String,
    ) -> Result<Arc<crate::OfflineReader>, FfiError> {
        let connection = self.connection.clone();
        let identity_for_outbox = identity.clone();
        let outbox_dir = std::path::PathBuf::from(&directory);
        let engine = self
            .runtime_handle
            .spawn(async move {
                let dir = std::path::PathBuf::from(directory);
                // The offline cache this database replaces.
                for old in [
                    "messages.sqlite3",
                    "messages.sqlite3-wal",
                    "messages.sqlite3-shm",
                    "shell.json",
                    "shell.tmp",
                ] {
                    let _ = tokio::fs::remove_file(dir.join(old)).await;
                }
                let settings = conn_cache::Settings {
                    max_background_subscriptions: Some(0),
                    ..conn_cache::Settings::default()
                };
                match conn_cache::Engine::open(
                    &dir.join(LOCAL_DATABASE),
                    &identity,
                    connection.clone(),
                    settings,
                )
                .await
                {
                    Ok(engine) => Ok((engine, true)),
                    // A device that cannot open the file (full, damaged) still shows threads,
                    // from memory: nothing survives a relaunch. Replies then get no outbox, as
                    // one in memory would lose a saved reply with the process; they go straight
                    // to the server and keep their draft when they cannot.
                    Err(e) => {
                        eprintln!("conn-ffi: device database failed ({e}); threads stay in memory");
                        conn_cache::Engine::open_in_memory(&identity, connection, settings)
                            .await
                            .map(|engine| (engine, false))
                    }
                }
            })
            .await
            .map_err(|_| FfiError::Closed)?
            .map_err(|e| FfiError::Connection {
                message: e.to_string(),
            })?;
        let (engine, on_disk) = engine;
        if on_disk {
            self.start_outbox(&engine, &identity_for_outbox, &outbox_dir);
        }
        self.enable_engine(engine, true)
    }

    /// Returns the normalized HTTP base URL this connection targets.
    #[must_use]
    pub fn server_url(&self) -> String {
        self.server_url.clone()
    }

    /// Orbit environment IDs of remote subagents still at work (`pending`, `running`, or
    /// `waiting`) belonging to open (unsettled, unarchived, undeleted) parent threads on this
    /// connection — matching Desktop's work-driven Instance demand.
    pub async fn active_remote_child_environments(&self) -> Vec<String> {
        let (tx, rx) = oneshot::channel();
        if self
            .ctrl_tx
            .send(PumpControl::ActiveRemoteChildren(tx))
            .is_err()
        {
            return Vec::new();
        }
        rx.await.unwrap_or_default()
    }

    pub fn worktree_setup(
        &self,
        thread_id: String,
    ) -> Result<Arc<crate::WorktreeSetupFeed>, FfiError> {
        self.ensure_connected()?;
        Ok(crate::WorktreeSetupFeed::start(
            self.connection.clone(),
            thread_id,
        ))
    }

    /// Starts a voice call on an existing Codex thread with the WebRTC offer `sdp`. The call
    /// belongs to the session that is up now: without one it fails as disconnected, and it is
    /// never sent again after a reconnect.
    pub fn start_voice_call(&self, thread_id: String, sdp: String) -> Arc<crate::VoiceCall> {
        crate::VoiceCall::start(&self.connection, &self.runtime_handle, &thread_id, sdp)
    }

    pub async fn turn_patch(
        &self,
        thread_id: String,
        turn: i64,
    ) -> Result<Vec<crate::feed::FfiFilePatch>, FfiError> {
        if turn < 1 {
            return Err(FfiError::InvalidInput {
                message: "Missing checkpoint ordinal".into(),
            });
        }
        let result = self
            .call_json(
                "orchestration.getTurnDiff",
                serde_json::json!({
                    "threadId":thread_id,"fromTurnCount":turn-1,"toTurnCount":turn
                }),
            )
            .await?;
        serde_json::from_value::<conn_contract::ThreadTurnDiff>(result)
            .map(|r| crate::feed::file_patches(&r.diff))
            .map_err(|err| FfiError::Rpc {
                message: err.to_string(),
            })
    }

    /// Mints the same scoped asset URL used by the web and mobile preview frames.
    pub async fn attachment_url(
        &self,
        id: String,
        name: String,
        mime: String,
        mcp_app: bool,
    ) -> Result<String, FfiError> {
        let mut resource = serde_json::json!({"_tag":"attachment","attachmentId":id,"fileName":name,"mimeType":mime,"disposition":"inline"});
        if mcp_app {
            resource["renderIntent"] = "mcp-app".into();
        }
        let result = self
            .call_json("assets.createUrl", serde_json::json!({"resource":resource}))
            .await?;
        let relative = result["relativeUrl"]
            .as_str()
            .ok_or_else(|| FfiError::Rpc {
                message: "Missing asset URL".into(),
            })?;
        let base = url::Url::parse(&self.server_url).map_err(|e| FfiError::InvalidUrl {
            message: e.to_string(),
        })?;
        let url = base.join(relative).map_err(|e| FfiError::InvalidUrl {
            message: e.to_string(),
        })?;
        if url.origin() != base.origin() {
            return Err(FfiError::InvalidUrl {
                message: "Unexpected asset origin".into(),
            });
        }
        Ok(url.to_string())
    }

    /// Loads and subscribes to `thread_id`, emitting snapshots to [`CoreListener::on_thread`].
    pub fn open_thread(&self, thread_id: String) {
        if self.disconnected.load(Ordering::Acquire) {
            return;
        }
        let _ = self.ctrl_tx.send(PumpControl::OpenThread(thread_id));
    }

    /// Leaves `thread_id`; the last few closed threads stay in memory for a quick return.
    pub fn close_thread(&self, thread_id: String) {
        if self.disconnected.load(Ordering::Acquire) {
            return;
        }
        let _ = self.ctrl_tx.send(PumpControl::CloseThread(thread_id));
    }

    /// Publishes the open thread's full snapshot again, for an app that got an append it could
    /// not apply.
    pub fn resync_thread(&self, thread_id: String) {
        let _ = self.ctrl_tx.send(PumpControl::ResyncThread(thread_id));
    }

    /// Read one page before the current window.
    pub fn load_earlier(&self, thread_id: String) {
        let _ = self
            .ctrl_tx
            .send(PumpControl::LoadHistory(thread_id, History::Older));
    }

    /// Read one page after the current window.
    pub fn load_newer(&self, thread_id: String) {
        let _ = self
            .ctrl_tx
            .send(PumpControl::LoadHistory(thread_id, History::Newer));
    }

    /// Seek directly to a visible timeline item, or the live tail when absent.
    pub fn seek_history(&self, thread_id: String, entry_id: Option<String>, request_id: String) {
        let _ = self.ctrl_tx.send(PumpControl::LoadHistory(
            thread_id,
            History::Seek {
                entry_id,
                request_id,
            },
        ));
    }

    /// Pin the visible row during live updates. None follows the live tail.
    pub fn set_history_anchor(&self, thread_id: String, entry_id: Option<String>) {
        let _ = self
            .ctrl_tx
            .send(PumpControl::HistoryAnchor(thread_id, entry_id));
    }

    /// Dispatches a user message to `thread_id` via `orchestration.dispatchCommand`.
    ///
    /// Mirrors desktop `SendDispatch`: when the thread is idle, starts immediately; while working,
    /// [`FfiSendMode::Steer`] steers the active run (`steer_active`), and [`FfiSendMode::Auto`] /
    /// [`FfiSendMode::Queue`] queue after the active run (`queue_after_active`).
    ///
    /// # Errors
    ///
    /// Returns [`FfiError::Closed`] if disconnected, or the mapped transport/RPC [`FfiError`].
    pub async fn send_message(
        &self,
        thread_id: String,
        text: String,
        mode: FfiSendMode,
    ) -> Result<(), FfiError> {
        self.send_with_files(thread_id, text, mode, None, &[]).await
    }

    pub fn composer_limits(&self) -> FfiComposerLimits {
        *self.limits.borrow()
    }

    /// Changes the text of a reply still on this device, and keeps only the files whose
    /// `pending:` ids are in `kept_attachment_ids` (all when `None`). It keeps its place; a
    /// refused one becomes a new message.
    ///
    /// # Errors
    /// Returns an error when the server may already have it, it is gone, or the device could
    /// not save the change.
    pub async fn edit_outbox(
        &self,
        message_id: String,
        text: String,
        kept_attachment_ids: Option<Vec<String>>,
    ) -> Result<(), FfiError> {
        self.change_outbox(move |outbox| {
            Box::pin(async move {
                let files = match kept_attachment_ids {
                    None => None,
                    Some(kept) => {
                        let entry = outbox
                            .list()
                            .await?
                            .into_iter()
                            .find(|e| e.message_id == message_id)
                            .ok_or(conn_cache::OutboxError::Missing)?;
                        let rows = crate::outbox::row_of(&entry, true, false);
                        Some(
                            entry
                                .files
                                .into_iter()
                                .zip(rows.attachments)
                                .filter(|(_, shown)| kept.contains(&shown.id))
                                .map(|(file, _)| file)
                                .collect::<Vec<_>>(),
                        )
                    }
                };
                outbox
                    .edit(&message_id, &text, files.as_deref())
                    .await
                    .map(|_| ())
            })
        })
        .await
    }

    /// Withdraws a reply still on this device: it will never be sent.
    ///
    /// # Errors
    /// Returns an error when the server may already have it or it is gone.
    pub async fn cancel_outbox(&self, message_id: String) -> Result<(), FfiError> {
        self.change_outbox(move |outbox| {
            Box::pin(async move { outbox.cancel(&message_id).await.map(|_| ()) })
        })
        .await
    }

    /// Uploads to this connection, then commits one idempotent launch or reply.
    /// # Errors
    /// Returns a file, upload, or dispatch error and leaves the caller's draft intact.
    pub async fn submit_composer(
        &self,
        target: FfiComposerTarget,
        key: String,
        text: String,
        files: Vec<FfiComposerFile>,
    ) -> Result<String, FfiError> {
        // The driver applies its shared probe deadline. Saving and dispatching never wait for the pong.
        self.probe(false);
        // A reply goes through the device outbox when the pairing has one: saved first, sent
        // when it can go, offline too.
        if let FfiComposerTarget::Reply { thread_id, mode } = &target
            && let Some(durable) = self.durable()
        {
            return self
                .enqueue_reply(&durable, thread_id, *mode, &key, &text, &files)
                .await
                .map(|()| thread_id.clone());
        }
        // Without a device outbox nothing keeps a reply while the server is away: it is refused
        // at once and the caller keeps the draft, instead of waiting on a reconnect.
        if matches!(target, FfiComposerTarget::Reply { .. })
            && !matches!(*self.status_watch.borrow(), FfiConnectionStatus::Connected)
        {
            return Err(FfiError::InvalidInput {
                message: "Not connected, and this device cannot save the message to send later."
                    .to_owned(),
            });
        }
        self.ensure_connected()?;
        let reader = self
            .image_reader
            .read()
            .ok()
            .and_then(|reader| reader.upgrade());
        let thread = match &target {
            FfiComposerTarget::New { .. } => format!("thread-{key}"),
            FfiComposerTarget::Reply { thread_id, .. } => thread_id.clone(),
        };
        let item = format!("turn-item:message-{key}");
        let result = async {
            let ready = self.ready_uploads(&files).await?;
            if let Some(reader) = &reader {
                // The picked images show from the cache instead of downloading again.
                let (reader, thread, item) = (reader.clone(), thread.clone(), item.clone());
                let picks: Vec<_> = ready
                    .iter()
                    .map(|upload| {
                        (
                            crate::FfiAttachment::from(&upload.attachment),
                            upload.bytes.clone(),
                        )
                    })
                    .collect();
                let _ = self
                    .runtime_handle
                    .spawn(async move {
                        for (index, (file, bytes)) in picks.into_iter().enumerate() {
                            let _ = reader.seed_pick(&thread, &item, index, file, &bytes).await;
                        }
                    })
                    .await;
            }
            let attachments: Vec<conn_contract::ChatAttachment> =
                ready.into_iter().map(|upload| upload.attachment).collect();
            match target {
                FfiComposerTarget::New {
                    project_id,
                    selection,
                } => {
                    let project = match project_id {
                        Some(id) => id,
                        None => self.ensure_scratch_project().await?,
                    };
                    self.launch_with_files(project, selection, text, &key, &attachments)
                        .await
                }
                FfiComposerTarget::Reply { thread_id, mode } => {
                    self.send_with_files(thread_id.clone(), text, mode, Some(&key), &attachments)
                        .await?;
                    Ok(thread_id)
                }
            }
        }
        .await;
        // A refused send gives its files back to the draft, uploads and all.
        if result.is_ok() {
            self.uploads_sent(&files);
        }
        result
    }

    /// Answers a pending approval request (`runtime-request.respond`).
    ///
    /// # Errors
    ///
    /// Returns [`FfiError::Closed`] if disconnected, or the mapped transport/RPC [`FfiError`].
    pub async fn respond_approval(
        &self,
        thread_id: String,
        request_id: String,
        decision: FfiApprovalDecision,
    ) -> Result<(), FfiError> {
        let command =
            conn_client::commands::respond_approval(&thread_id, &request_id, decision.as_wire())
                .map_err(|err| map_build_error("runtime-request.respond", err))?;
        self.dispatch_command(command).await
    }

    /// Submits answers for a pending `user_input_request` (`runtime-request.respond`).
    ///
    /// # Errors
    ///
    /// Returns [`FfiError::Closed`] if disconnected, or the mapped transport/RPC [`FfiError`].
    pub async fn respond_user_input(
        &self,
        thread_id: String,
        request_id: String,
        answers: Vec<FfiUserInputSubmission>,
    ) -> Result<(), FfiError> {
        let map: serde_json::Map<String, serde_json::Value> = answers
            .into_iter()
            .map(|entry| (entry.question_id, entry.value.to_json()))
            .collect();
        let command = conn_client::commands::respond_user_input(&thread_id, &request_id, &map)
            .map_err(|err| map_build_error("runtime-request.respond", err))?;
        self.dispatch_command(command).await
    }

    /// Dismisses a message-mode `user_input_request` without answering it
    /// (`thread.user-input.dismiss`).
    ///
    /// # Errors
    ///
    /// Returns [`FfiError::Closed`] if disconnected, or the mapped transport/RPC [`FfiError`].
    pub async fn dismiss_user_input(
        &self,
        thread_id: String,
        request_id: String,
    ) -> Result<(), FfiError> {
        let command = conn_client::commands::dismiss_user_input(&thread_id, &request_id)
            .map_err(|err| map_build_error("thread.user-input.dismiss", err))?;
        self.dispatch_command(command).await
    }

    /// Saves or declines a pending secret request (`secrets.answerRequest`).
    ///
    /// Pass `Some(secret)` to save (trimmed; blank strings are rejected) or `None` to decline.
    ///
    /// # Errors
    ///
    /// Returns [`FfiError::InvalidInput`] if a saved secret is blank, [`FfiError::Closed`] if
    /// disconnected, or the mapped transport/RPC [`FfiError`].
    pub async fn answer_secret_request(
        &self,
        thread_id: String,
        turn_item_id: String,
        secret: Option<String>,
    ) -> Result<(), FfiError> {
        let payload = conn_client::commands::secret_answer_payload(
            &thread_id,
            &turn_item_id,
            secret.as_deref(),
        )
        .ok_or_else(|| FfiError::InvalidInput {
            message: "secret value must not be empty".to_owned(),
        })?;
        self.call_json(SECRETS_ANSWER_REQUEST, payload)
            .await
            .map(|_| ())
    }

    /// What the thread details sheet lists for `thread_id`: from the shell, else from the open
    /// thread, else only the id. `None` only once the core has shut down.
    pub async fn thread_details(
        &self,
        thread_id: String,
    ) -> Option<crate::details::FfiThreadDetails> {
        let (reply, rx) = oneshot::channel();
        self.ctrl_tx
            .send(PumpControl::ThreadDetails { thread_id, reply })
            .ok()?;
        rx.await.ok()
    }

    /// The Git facts of `cwd` for the details sheet (`vcs.refreshStatus`, local only).
    ///
    /// # Errors
    ///
    /// Returns [`FfiError::Closed`] if disconnected, or the mapped transport/RPC [`FfiError`].
    pub async fn vcs_status(&self, cwd: String) -> Result<crate::details::FfiVcsSummary, FfiError> {
        let payload = serde_json::to_value(conn_contract::VcsRefreshStatusPayload {
            cwd,
            local_only: Some(true),
        })
        .map_err(|e| map_build_error("vcs.refreshStatus", e))?;
        let value = self.call_json("vcs.refreshStatus", payload).await?;
        serde_json::from_value::<conn_contract::VcsStatusResult>(value)
            .map(Into::into)
            .map_err(|e| FfiError::Rpc {
                message: format!("unexpected vcs.refreshStatus reply: {e}"),
            })
    }

    /// `Initialize Git` for a plain folder (`vcs.init`), as desktop's details card does.
    ///
    /// # Errors
    ///
    /// Returns [`FfiError::Closed`] if disconnected, or the mapped transport/RPC [`FfiError`].
    pub async fn init_git(&self, cwd: String) -> Result<(), FfiError> {
        let payload = serde_json::to_value(conn_contract::VcsInitInput { cwd, kind: None })
            .map_err(|e| map_build_error("vcs.init", e))?;
        self.call_json("vcs.init", payload).await.map(|_| ())
    }

    /// The composer's model chip and the thread settings sheet's model list for a thread or draft.
    /// `toggled` holds the sections the user folded or unfolded; `pending` is the row tapped but
    /// not saved yet, as `(instance_id, model)`.
    pub async fn model_picker(
        &self,
        target: FfiModelPickerTarget,
        query: String,
        toggled: Vec<String>,
        pending_instance_id: Option<String>,
        pending_model: Option<String>,
    ) -> FfiModelPicker {
        let (reply, rx) = oneshot::channel();
        let pending = pending_instance_id.zip(pending_model);
        let sent = self.ctrl_tx.send(PumpControl::ModelPicker {
            target,
            query,
            toggled,
            pending,
            reply,
        });
        let empty = FfiModelPicker::loading();
        if sent.is_err() {
            return empty;
        }
        rx.await.unwrap_or(empty)
    }

    /// Save in the thread settings sheet: switches `thread_id` to `model` on provider
    /// `instance_id` (`thread.model-selection.set`) only while the thread's catalog still offers
    /// it (`commitPendingModel`).
    ///
    /// # Errors
    ///
    /// Returns [`FfiError::Closed`] if disconnected, or the mapped transport/RPC [`FfiError`].
    pub async fn save_thread_model(
        &self,
        thread_id: String,
        instance_id: String,
        model: String,
    ) -> Result<FfiModelSave, FfiError> {
        self.save_thread_model_options(thread_id, instance_id, model, Default::default())
            .await
    }

    pub async fn save_thread_model_options(
        &self,
        thread_id: String,
        instance_id: String,
        model: String,
        changes: std::collections::HashMap<String, String>,
    ) -> Result<FfiModelSave, FfiError> {
        let target = FfiModelPickerTarget::Thread {
            thread_id: thread_id.clone(),
        };
        match self.model_save(target, instance_id, model, changes).await? {
            SaveDecision::Unchanged => Ok(FfiModelSave::Unchanged),
            SaveDecision::Unavailable => Ok(FfiModelSave::Unavailable),
            SaveDecision::NotReady => Ok(FfiModelSave::NotReady),
            SaveDecision::Send {
                instance_id,
                model,
                options,
            } => {
                let command = conn_client::commands::set_model_selection(
                    &thread_id,
                    &instance_id,
                    &model,
                    options.as_ref(),
                )
                .map_err(|err| map_build_error("thread.model-selection.set", err))?;
                self.dispatch_command(command).await?;
                Ok(FfiModelSave::Saved)
            }
        }
    }

    /// Validate a local edit without creating a project, opening a thread or dispatching.
    /// Returns no choice if the catalog no longer allows the edit.
    ///
    /// # Errors
    /// Returns [`FfiError::Closed`] if disconnected.
    pub async fn save_draft_model(
        &self,
        project_id: Option<String>,
        selection: Option<FfiDraftModel>,
        instance_id: String,
        model: String,
        changes: HashMap<String, String>,
    ) -> Result<Option<FfiDraftModel>, FfiError> {
        let target = FfiModelPickerTarget::Draft {
            project_id,
            selection,
        };
        let decision = self.model_save(target, instance_id, model, changes).await?;
        Ok(FfiDraftModel::from_decision(decision))
    }

    /// Keeps the thread's workspace catalog fresh while the model picker is open
    /// (`ProviderWorkspaceSnapshotScan`): asks the server to scan the thread's provider in the
    /// thread's cwd when that snapshot is missing, pending or expired, at most once per TTL, with a
    /// cooldown and three attempts after failures. Waits for the provider list; call again when
    /// it changes ([`CoreListener::on_providers_changed`]). Returns the milliseconds after which to
    /// call again while the server still discovers, if any.
    ///
    /// # Errors
    ///
    /// Returns [`FfiError::Closed`] if disconnected.
    pub async fn scan_workspace_models(
        &self,
        target: FfiModelPickerTarget,
    ) -> Result<Option<u64>, FfiError> {
        self.ensure_connected()?;
        let now_ms = now_epoch_ms();
        let (reply, rx) = oneshot::channel();
        self.ctrl_tx
            .send(PumpControl::PlanWorkspaceScan {
                target,
                now_ms,
                reply,
            })
            .map_err(|_| FfiError::Closed)?;
        let step = rx.await.map_err(|_| FfiError::Closed)?;
        let recheck = step
            .recheck_at_ms
            .map(|at| u64::try_from(at.saturating_sub(now_ms)).unwrap_or(0));
        let Some(scan) = step.request else {
            return Ok(recheck);
        };
        let payload = json!({
            "instanceId": scan.instance_id,
            "cwd": scan.cwd,
            "workspaceSnapshotsOnDemand": true,
        });
        let after = self
            .call_json(TAG_REFRESH_PROVIDERS, payload)
            .await
            .ok()
            .and_then(|value| {
                conn_contract::from_json::<conn_contract::ServerProviderUpdatedPayload>(value).ok()
            })
            .and_then(|reply| {
                reply
                    .providers
                    .into_iter()
                    .flatten()
                    .find(|provider| provider.instance_id == scan.instance_id)
            })
            .map(Box::new);
        let finished_at = now_epoch_ms();
        let (reply, rx) = oneshot::channel();
        self.ctrl_tx
            .send(PumpControl::FinishWorkspaceScan {
                scan,
                reply,
                after,
                now_ms: finished_at,
            })
            .map_err(|_| FfiError::Closed)?;
        // The deadline after the reply and its cooldown, so a scan that came back pending is
        // asked again.
        let recheck_at = rx.await.map_err(|_| FfiError::Closed)?;
        Ok(recheck_at.map(|at| u64::try_from(at.saturating_sub(finished_at)).unwrap_or(0)))
    }

    /// Stops the running turn on `thread_id` (`thread.stop`).
    ///
    /// # Errors
    ///
    /// Returns [`FfiError::Closed`] if disconnected, or the mapped transport/RPC [`FfiError`].
    pub async fn stop_thread(&self, thread_id: String) -> Result<(), FfiError> {
        let command = conn_client::commands::stop_thread(&thread_id)
            .map_err(|err| map_build_error("thread.stop", err))?;
        self.dispatch_command(command).await
    }

    /// `Send now` on a queued message: steers the active run when there is one, else starts the
    /// queued run (desktop `promote_queued_message`).
    ///
    /// # Errors
    ///
    /// Returns [`FfiError::Closed`] if disconnected, or the mapped transport/RPC [`FfiError`].
    pub async fn send_queued_now(&self, thread_id: String, run_id: String) -> Result<(), FfiError> {
        self.ensure_connected()?;
        let meta = self.thread_run_meta(&thread_id);
        let command =
            crate::queued::send_now_command(&thread_id, &run_id, meta.active_run_id.as_deref())
                .map_err(|err| map_build_error("queued send-now", err))?;
        self.dispatch_command(command).await
    }

    /// Removes a queued message from the queue (`queued-run.cancel`).
    ///
    /// # Errors
    ///
    /// Returns [`FfiError::Closed`] if disconnected, or the mapped transport/RPC [`FfiError`].
    pub async fn cancel_queued_message(
        &self,
        thread_id: String,
        run_id: String,
    ) -> Result<(), FfiError> {
        let command = conn_client::commands::cancel_queued_run(&thread_id, &run_id)
            .map_err(|err| map_build_error("queued-run.cancel", err))?;
        self.dispatch_command(command).await
    }

    /// Moves a queued run to sit right before `before_run_id`, or last when it is
    /// `None` (`queued-run.reorder`). Move up, move down and drag all use it.
    ///
    /// # Errors
    ///
    /// Returns [`FfiError::Closed`] if disconnected, or the mapped transport/RPC [`FfiError`].
    pub async fn reorder_queued_run(
        &self,
        thread_id: String,
        run_id: String,
        before_run_id: Option<String>,
    ) -> Result<(), FfiError> {
        let request = conn_state::QueueRequest::Reorder {
            thread_id,
            run_id,
            before_run_id,
        };
        self.send_queue_request(&request).await.map(|_| ())
    }

    /// Saves an edited queued message (`queued-run.edit`). `kept_attachment_ids` lists the
    /// message's files still wanted (`None` keeps them all); `files` are new ones to upload.
    ///
    /// # Errors
    ///
    /// Returns [`FfiError::InvalidInput`] for blank text, a file that cannot be uploaded, or a run
    /// that left the queue while its files changed; otherwise the mapped transport/RPC error.
    pub async fn edit_queued_message(
        &self,
        thread_id: String,
        run_id: String,
        text: String,
        kept_attachment_ids: Option<Vec<String>>,
        files: Vec<FfiComposerFile>,
    ) -> Result<(), FfiError> {
        self.ensure_connected()?;
        let text = text.trim().to_owned();
        // `conn-server` refuses a queued message without text.
        if text.is_empty() {
            return Err(FfiError::InvalidInput {
                message: "A queued message needs text.".to_owned(),
            });
        }
        let existing = if kept_attachment_ids.is_some() || !files.is_empty() {
            let (reply, rx) = oneshot::channel();
            self.ctrl_tx
                .send(PumpControl::QueuedAttachments {
                    thread_id: thread_id.clone(),
                    run_id: run_id.clone(),
                    reply,
                })
                .map_err(|_| FfiError::Closed)?;
            rx.await.map_err(|_| FfiError::Closed)?
        } else {
            None
        };
        let result = async {
            let uploaded = self
                .ready_uploads(&files)
                .await?
                .into_iter()
                .map(|upload| upload.attachment)
                .collect();
            let attachments =
                crate::queued::edit_attachments(existing, kept_attachment_ids, uploaded)?;
            let command = conn_client::commands::edit_queued_run(
                &thread_id,
                &run_id,
                &text,
                attachments.as_deref(),
            )
            .map_err(|err| map_build_error("queued-run.edit", err))?;
            self.dispatch_command(command).await
        }
        .await;
        if result.is_ok() {
            self.uploads_sent(&files);
        }
        result
    }

    /// Moves `thread_id` into (`settled = true`) or out of (`settled = false`) the Settled shelf
    /// (`thread.settle` / `thread.unsettle`).
    ///
    /// # Errors
    ///
    /// Returns [`FfiError::Closed`] if disconnected, or the mapped transport/RPC [`FfiError`].
    pub async fn settle_thread(&self, thread_id: String, settled: bool) -> Result<(), FfiError> {
        let command = conn_client::commands::settle_thread(&thread_id, settled)
            .map_err(|err| map_build_error("thread.settle", err))?;
        self.dispatch_command(command).await
    }

    /// Pins (`pinned = true`) or unpins (`pinned = false`) `thread_id` (`thread.pin` /
    /// `thread.unpin`).
    ///
    /// # Errors
    ///
    /// Returns [`FfiError::Closed`] if disconnected, or the mapped transport/RPC [`FfiError`].
    pub async fn pin_thread(&self, thread_id: String, pinned: bool) -> Result<(), FfiError> {
        let command = conn_client::commands::pin_thread(&thread_id, pinned)
            .map_err(|err| map_build_error("thread.pin", err))?;
        self.dispatch_command(command).await
    }

    /// Renames `thread_id` to `title` (`thread.metadata.update`).
    ///
    /// # Errors
    ///
    /// Returns [`FfiError::Closed`] if disconnected, or the mapped transport/RPC [`FfiError`].
    pub async fn rename_thread(&self, thread_id: String, title: String) -> Result<(), FfiError> {
        let command = conn_client::commands::rename_thread(&thread_id, &title)
            .map_err(|err| map_build_error("thread.metadata.update", err))?;
        self.dispatch_command(command).await
    }

    /// Permanently deletes `thread_id` (`thread.delete`).
    ///
    /// # Errors
    ///
    /// Returns [`FfiError::Closed`] if disconnected, or the mapped transport/RPC [`FfiError`].
    pub async fn delete_thread(&self, thread_id: String) -> Result<(), FfiError> {
        let command = conn_client::commands::delete_thread(&thread_id)
            .map_err(|err| map_build_error("thread.delete", err))?;
        self.dispatch_command(command).await
    }

    /// Marks `thread_id` unread so it appears as unseen (`thread.mark-unread`).
    ///
    /// # Errors
    ///
    /// Returns [`FfiError::Closed`] if disconnected, or the mapped transport/RPC [`FfiError`].
    pub async fn mark_thread_unread(&self, thread_id: String) -> Result<(), FfiError> {
        let command = conn_client::commands::mark_thread_unread(&thread_id)
            .map_err(|err| map_build_error("thread.mark-unread", err))?;
        self.dispatch_command(command).await
    }

    /// Creates a new thread in `project_id` with `text` as its first message via
    /// `orchestration.launchThread`, applies the returned projection, subscribes to the new
    /// thread, and returns the created thread id.
    ///
    /// # Errors
    ///
    /// Returns [`FfiError::Closed`] if disconnected, or the mapped transport/RPC [`FfiError`].
    pub async fn launch_thread(
        &self,
        project_id: String,
        text: String,
    ) -> Result<String, FfiError> {
        self.launch_with_files(
            project_id,
            None,
            text,
            &conn_client::commands::new_thread_id(),
            &[],
        )
        .await
    }

    /// Ensures the server's General / scratch project (`projects.ensureScratch`, `"No project"`)
    /// exists and returns its `project_id`.
    ///
    /// # Errors
    ///
    /// Returns [`FfiError::Closed`] if disconnected, or the mapped transport/RPC [`FfiError`].
    pub async fn ensure_scratch_project(&self) -> Result<String, FfiError> {
        let value = self.call_json(TAG_ENSURE_SCRATCH, json!({})).await?;
        value
            .get("projectId")
            .and_then(serde_json::Value::as_str)
            .filter(|id| !id.trim().is_empty())
            .map(str::to_owned)
            .ok_or_else(|| FfiError::Rpc {
                message: "projects.ensureScratch did not return a projectId".to_owned(),
            })
    }

    /// Launches a General (project-unbound) thread on this server by ensuring the scratch project
    /// (`projects.ensureScratch`) and calling [`Self::launch_thread`].
    ///
    /// # Errors
    ///
    /// Returns [`FfiError::Closed`] if disconnected, or the mapped transport/RPC [`FfiError`].
    pub async fn launch_general_thread(&self, text: String) -> Result<String, FfiError> {
        let project_id = self.ensure_scratch_project().await?;
        self.launch_thread(project_id, text).await
    }

    /// Probes liveness of the active transport (e.g. when returning from iOS background)
    /// without unconditionally tearing down a working socket.
    pub fn probe(&self, rebind_quic: bool) {
        if self.disconnected.load(Ordering::Acquire) {
            return;
        }
        self.connection.probe(rebind_quic);
    }

    /// Drops the active socket or reconnect backoff and reconnects immediately (e.g. when the
    /// user taps Retry).
    pub fn reconnect(&self) {
        if self.disconnected.load(Ordering::Acquire) {
            return;
        }
        self.connection.reconnect();
    }

    /// Closes the connection and stops the background event pump. Safe to call more than once.
    pub fn disconnect(&self) {
        if self.disconnected.swap(true, Ordering::AcqRel) {
            return;
        }
        let _ = self.ctrl_tx.send(PumpControl::Shutdown);
        if let Some(durable) = self.durable() {
            durable.nudge.notify_one();
        }
        self.connection.close();
    }
}

fn is_thread_deleted(item: &OrchestrationV2ThreadStreamItem) -> bool {
    matches!(
        item,
        OrchestrationV2ThreadStreamItem::Event(event)
            if matches!(
                &event.event,
                conn_contract::OrchestrationV2DomainEvent::ThreadArchived(ev)
                    if ev.r#type
                        == conn_contract::OrchestrationV2DomainEventThreadArchivedType::ThreadDeleted
            )
    )
}

fn parse_server_url(raw: &str) -> Result<url::Url, FfiError> {
    let url = url::Url::parse(raw.trim()).map_err(|err| FfiError::InvalidUrl {
        message: err.to_string(),
    })?;
    match url.scheme() {
        "http" | "https" if url.has_host() => Ok(url),
        _ => Err(FfiError::InvalidUrl {
            message: format!("expected http:// or https:// URL with host, got `{raw}`"),
        }),
    }
}

/// The server a connection's bearers belong to.
struct SessionIdentity {
    server_url: String,
    orbit_server_id: Option<String>,
    /// A reused Orbit bearer, reported once when the pump starts.
    reused_session: Option<FfiSavedSession>,
}

/// What the pump did, for the burst benchmark (`pump_bench`).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct PumpStats {
    pub events: u64,
    /// `build_thread_snapshot` calls for the app (saved views not counted).
    pub projections: u64,
    /// Thread snapshots handed to the listener.
    pub published: u64,
    /// Thread snapshots built but not handed over, being equal to the last one.
    pub skipped_equal: u64,
    /// Appends handed to the listener in place of a snapshot.
    pub appended: u64,
    /// Timeline entries read to publish: a snapshot reads its whole window, an append one.
    pub entries: u64,
}

/// Source of [`FfiThreadSnapshot::revision`]: one order across every connection of the process.
static NEXT_PUBLICATION: AtomicU64 = AtomicU64::new(1);

fn next_publication() -> u64 {
    NEXT_PUBLICATION.fetch_add(1, Ordering::Relaxed)
}

/// What happened to an open thread since its last publication, while only streaming text grew.
struct Growth {
    /// The [`ThreadState::revision`] the last publication and `items` together account for. Any
    /// other change moves the thread past it, and the next publication is a full snapshot.
    state_revision: u64,
    /// The streaming entries whose text grew.
    items: Vec<String>,
}

struct PumpState {
    stats: PumpStats,
    /// The thread engine, once the device database is open ([`ConnCore::prepare_offline`]).
    engine: Option<conn_cache::Engine>,
    follow_inventory: bool,
    reader: Option<Arc<crate::OfflineReader>>,
    /// Sends device reads back into the pump.
    ctrl_tx: mpsc::UnboundedSender<PumpControl>,
    identity: SessionIdentity,
    connection: Connection,
    listener: Arc<dyn CoreListener>,
    shell: ShellState,
    /// The thread list saved on the device, published until the server's shell is.
    saved_shell: Option<FfiShellSnapshot>,
    server_config: ServerConfigState,
    /// Workspace scan history by `(instance_id, cwd)`.
    workspace_scans: HashMap<(String, String), WorkspaceScanState>,
    open_threads: HashSet<String>,
    /// When the engine's kept set follows the shell again; `kept_once` after the first time.
    kept_due: Option<Instant>,
    kept_once: bool,
    ended_threads: HashSet<String>,
    shell_snapshot_required: bool,
    pending_older_page: Option<oneshot::Sender<Option<conn_state::OlderPageRequest>>>,
    coalescer: SnapshotCoalescer,
    /// The last thread snapshot handed to the listener, per open thread.
    published: HashMap<String, FfiThreadSnapshot>,
    growth: HashMap<String, Growth>,
    /// A close and rapid reopen may have the same thread id but different reads.
    next_ticket: u64,
    opening: HashMap<String, u64>,
    history: HashMap<String, (u64, History)>,
    completed_seek: HashMap<String, String>,
    history_failed: HashSet<String>,
    /// Replies on their way, per thread, as the outbox last listed them.
    outbox: HashMap<String, Vec<crate::outbox::FfiOutboxRow>>,
    /// Where the message ids the threads' own rows show go, to end their outbox entries.
    outbox_echoed: Option<mpsc::UnboundedSender<(String, Vec<String>)>>,
    /// Threads whose full snapshot arrived since their outbox rows were listed.
    outbox_superseded: HashSet<String>,
    /// The server's clock minus ours (ms), from the config's `serverTime`.
    server_clock_offset_ms: i64,
    /// When this connection last changed status: the config request goes out after it.
    status_changed_at_ms: i64,
    thread_runs: Arc<RwLock<HashMap<String, ThreadRunMeta>>>,
    shell_watch: watch::Sender<Option<FfiShellSnapshot>>,
    roll_up_watch: watch::Sender<Option<Arc<ShellState>>>,
    status_watch: watch::Sender<FfiConnectionStatus>,
    limits: watch::Sender<FfiComposerLimits>,
    /// `conn_client::perf` lines still to log: the shell of this connection, opened threads.
    perf_shell_pending: bool,
    perf_drawn_pending: HashSet<String>,
}

impl PumpState {
    fn new(
        connection: Connection,
        ctrl_tx: mpsc::UnboundedSender<PumpControl>,
        listener: Arc<dyn CoreListener>,
        thread_runs: Arc<RwLock<HashMap<String, ThreadRunMeta>>>,
        (shell_watch, roll_up_watch, status_watch, limits): (
            watch::Sender<Option<FfiShellSnapshot>>,
            watch::Sender<Option<Arc<ShellState>>>,
            watch::Sender<FfiConnectionStatus>,
            watch::Sender<FfiComposerLimits>,
        ),
        identity: SessionIdentity,
    ) -> Self {
        Self {
            stats: PumpStats::default(),
            engine: None,
            follow_inventory: true,
            reader: None,
            ctrl_tx,
            identity,
            connection,
            listener,
            shell: ShellState::default(),
            saved_shell: None,
            server_config: ServerConfigState::new(),
            workspace_scans: HashMap::new(),
            open_threads: HashSet::new(),
            kept_due: None,
            kept_once: false,
            ended_threads: HashSet::new(),
            shell_snapshot_required: false,
            pending_older_page: None,
            coalescer: SnapshotCoalescer::default(),
            published: HashMap::new(),
            growth: HashMap::new(),
            next_ticket: 0,
            opening: HashMap::new(),
            history: HashMap::new(),
            completed_seek: HashMap::new(),
            history_failed: HashSet::new(),
            outbox: HashMap::new(),
            outbox_echoed: None,
            outbox_superseded: HashSet::new(),
            server_clock_offset_ms: 0,
            status_changed_at_ms: now_epoch_ms(),
            thread_runs,
            shell_watch,
            roll_up_watch,
            status_watch,
            limits,
            perf_shell_pending: true,
            perf_drawn_pending: HashSet::new(),
        }
    }

    /// The open thread's header and shared state from its record: its shell row, else its own
    /// stream's record with the goal that stream retains or explicitly cleared
    /// ([`ThreadSnapshotMeta::resolve`]). `None` while neither is known.
    fn resolve_thread_meta(&self, thread_id: &str) -> Option<ThreadSnapshotMeta> {
        let timeline = self.thread(thread_id);
        conn_state::thread_details::ThreadRecord::resolve(&self.shell, timeline, thread_id)?;
        let connected = !crate::open_thread::connection_lost(&self.status_watch.borrow());
        Some(ThreadSnapshotMeta::resolve(
            &self.shell,
            timeline,
            thread_id,
            connected,
        ))
    }

    /// The header and shared state of every open thread the app draws, to compare across a
    /// change that may move them without touching their timelines.
    fn open_metas(&self) -> Vec<(String, Option<ThreadSnapshotMeta>)> {
        self.open_threads
            .iter()
            .filter(|id| {
                self.thread(id)
                    .is_some_and(|state| state.synchronized || !state.entries.is_empty())
            })
            .map(|id| (id.clone(), self.resolve_thread_meta(id)))
            .collect()
    }

    /// Marks the open threads whose header or shared state moved since `before`.
    fn mark_changed_metas(&mut self, before: Vec<(String, Option<ThreadSnapshotMeta>)>) {
        for (thread_id, meta) in before {
            if self.resolve_thread_meta(&thread_id) != meta {
                self.coalescer.mark_thread(&thread_id);
            }
        }
    }

    fn project_root(&self, id: &str) -> Option<String> {
        self.shell.project(id).map(|p| p.workspace_root.clone())
    }

    /// General has no project (and thus no default) until Send resolves scratch.
    fn draft_thread(
        &self,
        project_id: Option<String>,
        selection: Option<&FfiDraftModel>,
    ) -> PickerThread {
        let defaults = project_id
            .as_deref()
            .filter(|id| selection.is_none() && self.shell.project(id).is_some())
            .map(|id| self.resolve_launch_defaults(id));
        PickerThread::draft(
            project_id,
            selection,
            defaults.as_ref().map(|d| &d.model_selection),
        )
        .or_project_root(|id| self.project_root(id))
    }

    /// An existing thread waits for its shell row or live detail before offering models.
    fn picker_thread(&self, target: FfiModelPickerTarget) -> Option<PickerThread> {
        let thread = match target {
            FfiModelPickerTarget::Draft {
                project_id,
                selection,
            } => {
                return Some(self.draft_thread(project_id, selection.as_ref()));
            }
            FfiModelPickerTarget::Thread { ref thread_id } => self
                .shell
                .find_thread(thread_id)
                .map(PickerThread::from_shell)
                .or_else(|| {
                    self.thread(thread_id)?
                        .thread()
                        .map(PickerThread::from_projection)
                })?,
        };
        Some(thread.or_project_root(|id| self.project_root(id)))
    }

    /// The catalog of what the thread may pick (conn-state's `thread_catalog`).
    fn catalog_for(&self, thread: &PickerThread) -> conn_state::providers::ModelCatalog {
        self.server_config.thread_catalog(&thread.scope())
    }

    /// `planProviderWorkspaceSnapshotRefresh` for the thread's provider and cwd. Nothing is asked
    /// before the provider list arrives.
    fn plan_workspace_scan(
        &mut self,
        target: FfiModelPickerTarget,
        now_ms: i64,
    ) -> WorkspaceScanStep {
        let idle = WorkspaceScanStep {
            request: None,
            recheck_at_ms: None,
        };
        if !self.server_config.is_loaded() {
            return idle;
        }
        let Some(thread) = self.picker_thread(target) else {
            return idle;
        };
        let (Some(instance_id), Some(cwd)) = (thread.instance_id, thread.cwd) else {
            return idle;
        };
        let provider = self.server_config.provider(&instance_id);
        let key = (instance_id.clone(), cwd.clone());
        let previous = self.workspace_scans.get(&key).copied().unwrap_or_default();
        let plan = plan_workspace_scan(previous, provider, &cwd, now_ms);
        let before = provider.cloned().map(Box::new);
        self.workspace_scans.insert(key, plan.state);
        WorkspaceScanStep {
            request: plan.refresh.then_some(WorkspaceScanRequest {
                instance_id,
                cwd,
                requested_at_ms: now_ms,
                before,
            }),
            recheck_at_ms: plan.recheck_at_ms,
        }
    }

    /// The scan's reply: a reply without a complete new snapshot cools down; a reply dropped
    /// because the provider changed meanwhile lets the next plan scan at once.
    fn finish_workspace_scan(
        &mut self,
        scan: &WorkspaceScanRequest,
        after: Option<&conn_contract::ServerProvidersItemItem>,
        now_ms: i64,
    ) -> Option<i64> {
        let key = (scan.instance_id.clone(), scan.cwd.clone());
        let state = self.workspace_scans.get(&key).copied()?;
        let refreshed = workspace_scan_refreshed(scan.before.as_deref(), after, &scan.cwd, now_ms);
        let held = self.server_config.provider(&scan.instance_id);
        let held_complete = held
            .and_then(|provider| workspace_snapshot(provider, &scan.cwd))
            .is_some_and(|snapshot| !workspace_snapshot_pending(snapshot));
        let next = if !refreshed {
            fail_workspace_scan(
                state,
                scan.requested_at_ms,
                now_ms,
                WORKSPACE_SCAN_RETRY_COOLDOWN_MS,
            )
        } else if !held_complete {
            fail_workspace_scan(state, scan.requested_at_ms, now_ms, 0)
        } else {
            state
        };
        self.workspace_scans.insert(key, next);
        // What the next plan would say: a scan the server still runs looks again after its
        // cooldown (`recheckAt`).
        let pending = after
            .or(held)
            .and_then(|provider| workspace_snapshot(provider, &scan.cwd))
            .is_some_and(workspace_snapshot_pending);
        if pending {
            next.retry_not_before_ms
        } else {
            None
        }
    }

    fn resolve_launch(
        &self,
        project_id: String,
        selection: Option<FfiDraftModel>,
    ) -> Result<LaunchDefaults, FfiError> {
        let mut defaults = self.resolve_launch_defaults(&project_id);
        if let Some(saved) = selection {
            let thread = self.draft_thread(Some(project_id), Some(&saved));
            defaults.model_selection = saved
                .validated_selection(&self.catalog_for(&thread))
                .ok_or_else(|| FfiError::InvalidInput {
                    message:
                        "Model or settings unavailable for this project. Check your selection."
                            .into(),
                })?;
        }
        Ok(defaults)
    }

    fn resolve_launch_defaults(&self, project_id: &str) -> LaunchDefaults {
        let template = self.shell.threads_for_project(project_id).next();
        let model_selection = self
            .shell
            .project(project_id)
            .and_then(|p| p.default_model_selection.as_ref())
            .or_else(|| template.map(|t| &t.model_selection))
            .or_else(|| self.shell.threads.first().map(|t| &t.model_selection))
            .or_else(|| {
                self.shell
                    .archived_threads
                    .first()
                    .map(|t| &t.model_selection)
            })
            .cloned()
            .unwrap_or_else(|| conn_contract::ModelSelection {
                provider: None,
                instance_id: Some(Some(json!("claudeAgent"))),
                model: json!("haiku"),
                options: None,
            });

        let runtime_mode = template
            .map(|t| conn_contract::to_json(&t.runtime_mode))
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_else(|| "full-access".to_owned());

        let interaction_mode = template
            .map(|t| conn_contract::to_json(&t.interaction_mode))
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_else(|| "default".to_owned());

        LaunchDefaults {
            model_selection,
            runtime_mode,
            interaction_mode,
        }
    }

    fn update_thread_run_meta(&self, thread_id: &str, state: &ThreadState) {
        if let Ok(mut guard) = self.thread_runs.write() {
            guard.insert(
                thread_id.to_owned(),
                ThreadRunMeta {
                    working: state.working,
                    active_run_id: state.active_run_id().map(str::to_owned),
                },
            );
        }
    }

    fn sync_shell_run_meta(&self) {
        if let Ok(mut guard) = self.thread_runs.write() {
            for thread in &self.shell.threads {
                // A recently closed window no longer receives changes. Use shell
                // activity until the visible subscription has caught up.
                if self.open_threads.contains(&thread.id)
                    && self
                        .engine
                        .as_ref()
                        .is_some_and(|engine| engine.is_synchronized(&thread.id))
                {
                    continue;
                }
                guard.insert(
                    thread.id.clone(),
                    ThreadRunMeta {
                        // Running work stays visible while the thread asks for something, so a
                        // send queues or steers instead of starting a new run.
                        working: thread_running_work(thread),
                        active_run_id: thread.active_run_id.clone(),
                    },
                );
            }
        }
    }

    fn handle_control(&mut self, ctrl: PumpControl) -> bool {
        match ctrl {
            PumpControl::BeginOlderPage(reply) => {
                if self.shell.synchronized {
                    self.begin_older_page(reply);
                } else if self.pending_older_page.is_none() {
                    self.pending_older_page = Some(reply);
                } else {
                    let _ = reply.send(None);
                }
                true
            }
            PumpControl::FinishOlderPage(request, page) => {
                if let Some(page) = page {
                    self.shell.apply_older_page(&request, page);
                } else {
                    self.shell.older_page_failed(&request);
                }
                if self.shell.synchronized {
                    self.mark_shell();
                    self.save_shell(false);
                }
                true
            }
            PumpControl::EnableEngine {
                mut engine,
                reader,
                follow_inventory,
            } => {
                self.follow_inventory = follow_inventory;
                let saved = engine.take_saved_shell();
                self.opening.clear();
                self.history.clear();
                self.completed_seek.clear();
                self.history_failed.clear();
                self.engine = Some(*engine);
                self.reader = Some(reader);
                if let Some(mut saved) = saved.filter(|_| !self.shell.synchronized) {
                    if let Some(id) = self.shell.server_environment_id() {
                        saved.name_environment(id);
                    }
                    self.publish_saved_shell(build_shell_snapshot(&saved, |_| None));
                }
                self.kept_once = false;
                self.schedule_kept();
                let open: Vec<String> = self.open_threads.iter().cloned().collect();
                for thread_id in open {
                    self.open_in_engine(&thread_id);
                }
                true
            }
            PumpControl::NameEnvironment(environment_id) => {
                self.shell.name_environment(&environment_id);
                if self.shell.synchronized {
                    self.mark_shell();
                }
                true
            }
            PumpControl::HubFilings(hub) => {
                self.shell.set_hub_filings(hub);
                if self.shell.synchronized {
                    self.mark_shell();
                }
                true
            }
            PumpControl::OpenThread(thread_id) => {
                self.open_threads.insert(thread_id.clone());
                self.ended_threads.remove(&thread_id);
                if conn_client::perf::enabled() {
                    self.perf_drawn_pending.insert(thread_id.clone());
                }
                self.published.remove(&thread_id);
                self.open_in_engine(&thread_id);
                true
            }
            PumpControl::FinishOpen {
                ticket,
                thread_id,
                window,
                read_ms,
            } => {
                if self.opening.get(&thread_id) != Some(&ticket) {
                    return true;
                }
                self.opening.remove(&thread_id);
                let Some(engine) = &mut self.engine else {
                    return true;
                };
                let local = window.is_some();
                if engine.finish_open(&thread_id, window) {
                    // Stream items that waited for the window are applied now.
                    if let Some(state) = self.thread(&thread_id) {
                        self.update_thread_run_meta(&thread_id, state);
                    }
                    let shown = self.show_if_open(&thread_id);
                    if self.open_threads.contains(&thread_id) {
                        self.mark_shell();
                    }
                    conn_client::perf_log!(
                        "ffi.open_local thread={thread_id} read_ms={read_ms:.1} local={local} shown={shown}"
                    );
                }
                true
            }
            PumpControl::ResyncThread(thread_id) => {
                self.published.remove(&thread_id);
                self.show_if_open(&thread_id);
                true
            }
            PumpControl::CloseThread(thread_id) => {
                self.open_threads.remove(&thread_id);
                self.ended_threads.remove(&thread_id);
                self.cancel_history(&thread_id);
                self.completed_seek.remove(&thread_id);
                self.history_failed.remove(&thread_id);
                self.perf_drawn_pending.remove(&thread_id);
                self.coalescer.cancel_thread(&thread_id);
                self.published.remove(&thread_id);
                self.growth.remove(&thread_id);
                if let Some(engine) = &mut self.engine {
                    self.opening.remove(&thread_id);
                    engine.close_thread(&thread_id);
                }
                if self.shell.synchronized {
                    self.mark_shell();
                }
                true
            }
            PumpControl::SaveShell(saved) => {
                self.save_shell(true);
                if let Some(engine) = &self.engine {
                    let flush = engine.flush();
                    tokio::spawn(async move {
                        flush.await;
                        let _ = saved.send(());
                    });
                }
                true
            }
            PumpControl::LoadHistory(id, request) => {
                self.load_history(&id, request);
                true
            }
            PumpControl::HistoryAnchor(id, entry_id) => {
                if self.open_threads.contains(&id)
                    && let Some(engine) = &mut self.engine
                {
                    engine.set_history_anchor(&id, entry_id.as_deref());
                }
                true
            }
            PumpControl::FinishHistory {
                thread_id,
                ticket,
                window,
            } => {
                if self
                    .history
                    .get(&thread_id)
                    .is_some_and(|(active, _)| *active == ticket)
                    && let Some((_, request)) = self.history.remove(&thread_id)
                    && let Some(engine) = &mut self.engine
                {
                    let applied = request.finish(engine, &thread_id, window);
                    self.history_finished(&thread_id, request, applied);
                }
                true
            }
            PumpControl::Outbox { rows, echoed } => {
                let changed: Vec<String> = rows
                    .keys()
                    .chain(self.outbox.keys())
                    .filter(|thread| rows.get(*thread) != self.outbox.get(*thread))
                    .cloned()
                    .collect();
                self.outbox = rows;
                self.outbox_echoed = Some(echoed);
                for thread in changed {
                    self.coalescer.force_thread(&thread);
                }
                true
            }
            PumpControl::QueuedAttachments {
                thread_id,
                run_id,
                reply,
            } => {
                let files = self.thread(&thread_id).and_then(|state| {
                    state.entries.iter().find_map(|entry| match entry {
                        conn_state::TimelineEntry::QueuedUser {
                            run_id: queued,
                            attachments,
                            ..
                        } if *queued == run_id => Some(attachments.clone()),
                        _ => None,
                    })
                });
                let _ = reply.send(files);
                true
            }
            PumpControl::ResolveLaunchDefaults {
                project_id,
                selection,
                reply,
            } => {
                let _ = reply.send(self.resolve_launch(project_id, selection));
                true
            }
            PumpControl::ApplyLaunchedThread {
                thread_id,
                projection,
                sequence,
                reply,
            } => {
                // The launch reply is the thread's first window: store it, then open from it.
                if let (Some(engine), Some(projection), Some(sequence)) =
                    (&mut self.engine, *projection, sequence)
                {
                    let snapshot = json!({
                        "kind": "snapshot",
                        "snapshotSequence": sequence,
                        "projection": projection,
                    });
                    match conn_contract::from_json::<OrchestrationV2ThreadStreamItem>(snapshot) {
                        Ok(item) => {
                            engine.handle(&thread_id, item);
                        }
                        Err(error) => warn!("conn-ffi launch projection: {error}"),
                    }
                }
                self.open_threads.insert(thread_id.clone());
                self.ended_threads.remove(&thread_id);
                self.published.remove(&thread_id);
                self.open_in_engine(&thread_id);
                let _ = reply.send(());
                true
            }
            PumpControl::ModelPicker {
                target,
                query,
                toggled,
                pending,
                reply,
            } => {
                let picker = match self.picker_thread(target) {
                    Some(thread) => {
                        let input = PickerInput {
                            query: &query,
                            toggled: &toggled,
                            pending: pending.as_ref().map(|(i, m)| (i.as_str(), m.as_str())),
                        };
                        build_model_picker(
                            &self.catalog_for(&thread),
                            self.server_config.is_loaded(),
                            &thread,
                            &input,
                        )
                    }
                    // No shell row and no detail yet: loading, never an empty scope.
                    None => FfiModelPicker::loading(),
                };
                let _ = reply.send(picker);
                true
            }
            PumpControl::ModelSave {
                target,
                instance_id,
                model,
                changes,
                reply,
            } => {
                let decision = match self.picker_thread(target) {
                    Some(thread) => model_to_save(
                        &self.catalog_for(&thread),
                        &thread,
                        &instance_id,
                        &model,
                        &changes,
                    ),
                    None => SaveDecision::NotReady,
                };
                let _ = reply.send(decision);
                true
            }
            PumpControl::PlanWorkspaceScan {
                target,
                now_ms,
                reply,
            } => {
                let step = self.plan_workspace_scan(target, now_ms);
                let _ = reply.send(step);
                true
            }
            PumpControl::FinishWorkspaceScan {
                scan,
                reply,
                after,
                now_ms,
            } => {
                let _ = reply.send(self.finish_workspace_scan(&scan, after.as_deref(), now_ms));
                true
            }
            PumpControl::ThreadDetails { thread_id, reply } => {
                let details = crate::details::thread_details(
                    &self.shell,
                    self.thread(&thread_id),
                    self.server_config.catalog(),
                    &thread_id,
                    now_epoch_ms() / 1000,
                );
                let _ = reply.send(details);
                true
            }
            PumpControl::ActiveRemoteChildren(reply) => {
                let open_parents: HashSet<String> = self
                    .shell
                    .threads
                    .iter()
                    .filter(|t| {
                        t.settled_at.is_none() && t.archived_at.is_none() && t.deleted_at.is_none()
                    })
                    .map(|t| t.id.clone())
                    .collect();
                let own_env = self.shell.server_environment_id().map(str::to_owned);
                let mut envs: HashSet<String> = HashSet::new();
                if let Some(engine) = &self.engine {
                    for (parent, state) in engine.threads() {
                        if !open_parents.contains(parent) {
                            continue;
                        }
                        for record in state.subagents.values().filter(|record| record.live()) {
                            if let Some((env, _)) = &record.remote_child
                                && own_env.as_deref() != Some(env.as_str())
                            {
                                envs.insert(env.clone());
                            }
                        }
                    }
                    let query = engine.active_remote_children();
                    tokio::spawn(async move {
                        if let Ok(rows) = query.await {
                            for work in rows {
                                if open_parents.contains(&work.parent_thread_id)
                                    && own_env.as_deref() != Some(work.environment_id.as_str())
                                {
                                    envs.insert(work.environment_id);
                                }
                            }
                        }
                        let mut out: Vec<String> = envs.into_iter().collect();
                        out.sort();
                        let _ = reply.send(out);
                    });
                } else {
                    let _ = reply.send(Vec::new());
                }
                true
            }
            #[cfg(test)]
            PumpControl::Stats(reply) => {
                let _ = reply.send(self.stats);
                true
            }
            PumpControl::Shutdown => false,
        }
    }

    fn handle_event(&mut self, event: ClientEvent) {
        self.stats.events += 1;
        match event {
            ClientEvent::Status(status) => {
                let metas_before = self.open_metas();
                if conn_client::perf::enabled() {
                    conn_client::perf::mark(&format!("core.status_{status:?}").replace(' ', ""));
                }
                // The driver resumes from its last received sequence, even mid-replay. Keep
                // reducing into this shell, but publish only after this subscription's marker.
                self.invalidate_shell();
                self.shell_snapshot_required = false;
                self.perf_shell_pending = true;
                self.status_changed_at_ms = now_epoch_ms();
                let ffi_status: FfiConnectionStatus = status.into();
                // Connected again: a page that failed offline may load now.
                if matches!(ffi_status, FfiConnectionStatus::Connected) {
                    for thread_id in std::mem::take(&mut self.history_failed) {
                        if self.open_threads.contains(&thread_id) {
                            self.coalescer.force_thread(&thread_id);
                        }
                    }
                }
                self.status_watch.send_replace(ffi_status.clone());
                self.listener.on_status(ffi_status);
                // A lost or recovered connection changes the open thread's activity.
                self.mark_changed_metas(metas_before);
            }
            ClientEvent::BearerIssued(token) => {
                self.listener.on_bearer_issued(FfiSavedSession {
                    server_url: self.identity.server_url.clone(),
                    bearer: token,
                    orbit_server_id: self.identity.orbit_server_id.clone(),
                    orbit_instance_id: None,
                    environment_id: self.identity.orbit_server_id.clone(),
                });
            }
            ClientEvent::Shell(item) => {
                // A shell-only change (a goal, a visit, a request, a child asking) moves the
                // open thread's shared state without a timeline event.
                let metas_before = self.open_metas();
                let change = self.shell.apply(item);
                if self.shell_snapshot_required {
                    self.shell.synchronized = false;
                }
                if self.shell.synchronized {
                    self.mark_shell();
                    self.schedule_kept();
                    self.save_shell(false);
                }
                if !change.threads_changed.is_empty() {
                    self.resubscribe_ended_threads();
                }
                if change.snapshot_required {
                    self.invalidate_shell();
                    self.shell_snapshot_required = true;
                    self.connection.subscribe_shell_with_idle_subagents();
                }

                // Header metadata (title/branch/model) and the shared state of open threads may
                // have changed, also for a parent whose child's row changed; a change that leaves
                // the snapshot equal publishes nothing.
                self.mark_changed_metas(metas_before);
            }
            ClientEvent::Thread {
                thread_id,
                item,
                generation,
            } => {
                if self.engine.is_none() {
                    return;
                }
                if self
                    .engine
                    .as_ref()
                    .is_some_and(|engine| !engine.is_current_generation(&thread_id, generation))
                {
                    return;
                }
                if let Some(entry_id) = self
                    .thread(&thread_id)
                    .and_then(|state| state.grown_text(&item))
                    .map(str::to_owned)
                {
                    self.grow_thread(&thread_id, entry_id, item, generation);
                    return;
                }
                let force_emit = matches!(
                    item,
                    OrchestrationV2ThreadStreamItem::Snapshot(_)
                        | OrchestrationV2ThreadStreamItem::Synchronized(_)
                );
                let is_snapshot = matches!(item, OrchestrationV2ThreadStreamItem::Snapshot(_));
                // Text appended to a streaming item: the only change that publishes at the
                // slower streamed-text cadence. A preview that starts or ends does not.
                let appended_text = matches!(
                    &item,
                    OrchestrationV2ThreadStreamItem::LivePreview(preview) if preview.action == "append"
                );
                // An item's first streamed text shows at once: it never waits for a window that
                // the run's start or the user's own message opened just before it.
                let first_text = match &item {
                    OrchestrationV2ThreadStreamItem::LivePreview(preview) => {
                        self.thread(&thread_id).is_some_and(|state| {
                            state
                                .live_preview(&preview.item_id)
                                .is_none_or(|shown| shown.text.is_empty())
                        })
                    }
                    _ => false,
                };
                if is_snapshot {
                    self.history_failed.remove(&thread_id);
                }
                if is_snapshot && self.outbox.contains_key(&thread_id) {
                    // A full snapshot after the server took a reply must hold its row: an
                    // accepted reply missing from it is no longer on its way.
                    self.outbox_superseded.insert(thread_id.clone());
                }
                let deleted = is_thread_deleted(&item);
                // Only an open thread's header is drawn.
                let open = self.open_threads.contains(&thread_id);
                let meta_before = open.then(|| self.resolve_thread_meta(&thread_id)).flatten();
                let agents_before = self.agent_records(&thread_id);
                let applying = Instant::now();
                let changed = self
                    .engine
                    .as_mut()
                    .is_some_and(|engine| engine.handle_for(&thread_id, generation, item));
                // A fresh snapshot invalidates engine reads. Discard its old edge requests,
                // but honor an explicit jump (including one restoring a cold device preview).
                if is_snapshot
                    && let Some((_, request @ History::Seek { .. })) =
                        self.history.remove(&thread_id)
                {
                    self.load_history(&thread_id, request);
                }
                let apply_ms = conn_client::perf::ms_since(applying);
                if let Some(state) = self.thread(&thread_id) {
                    if changed && let Some(reader) = &self.reader {
                        reader.bind_picks(state);
                    }
                    self.update_thread_run_meta(&thread_id, state);
                }
                // A parent's record carries its subagents' state, which the thread list shows:
                // only a change to those records reaches the list, not every streamed event.
                if changed && self.agent_records(&thread_id) != agents_before {
                    self.mark_shell();
                }
                // A thread-level event (model, title, ...) changes the header, not the timeline.
                let meta = open.then(|| self.resolve_thread_meta(&thread_id)).flatten();
                let emit = changed || force_emit || meta != meta_before;
                if open && emit {
                    if first_text && changed {
                        self.coalescer.force_thread(&thread_id);
                    } else if appended_text && meta == meta_before {
                        self.coalescer.mark_thread_text(&thread_id);
                    } else {
                        self.coalescer.mark_thread(&thread_id);
                    }
                }
                if force_emit {
                    conn_client::perf_log!(
                        "ffi.thread_applied thread={thread_id} apply_ms={apply_ms:.1} marked={}",
                        open && emit
                    );
                }
                if deleted {
                    self.listener.on_thread_deleted(thread_id);
                }
            }
            ClientEvent::ThreadStale {
                thread_id,
                generation,
            } => {
                if let Some(engine) = &mut self.engine {
                    engine.mark_stale_for(&thread_id, generation);
                }
            }
            ClientEvent::StreamEnded {
                tag,
                key,
                error,
                generation,
            } => {
                if tag == TAG_SUBSCRIBE_THREAD {
                    if self
                        .engine
                        .as_ref()
                        .is_some_and(|engine| !engine.is_current_generation(&key, generation))
                    {
                        return;
                    }
                    if error
                        .as_deref()
                        .is_some_and(conn_cache::is_thread_not_found_error)
                    {
                        let was_open = self.open_threads.contains(&key);
                        self.ended_threads.remove(&key);
                        if let Some(engine) = &mut self.engine {
                            engine.forget_missing(&key, generation);
                        }
                        if was_open {
                            self.listener.on_thread_deleted(key);
                        }
                        return;
                    }
                }
                if let Some(ref err) = error {
                    warn!("conn-ffi stream ended ({tag})");
                    self.listener.on_error(err.clone());
                }
                if tag == TAG_SUBSCRIBE_SHELL {
                    self.invalidate_shell();
                    if self.shell_snapshot_required || error.is_none() {
                        self.shell_snapshot_required = false;
                        self.connection.subscribe_shell_with_idle_subagents();
                    }
                } else if tag == TAG_SUBSCRIBE_THREAD && error.is_none() {
                    // A refused stream stays down until the thread opens again or the next
                    // connection: asking on every shell change loops against the server.
                    self.ended_threads.insert(key);
                    self.resubscribe_ended_threads();
                }
            }
            ClientEvent::ServerConfig(event) => {
                if let conn_contract::ServerConfigStreamEvent::Snapshot(s) = event.as_ref() {
                    self.record_server_clock(s.config.server_time.as_deref());
                }
                let limits_changed =
                    if let conn_contract::ServerConfigStreamEvent::Snapshot(s) = event.as_ref() {
                        let caps = &s.config.environment.capabilities;
                        let limits = FfiComposerLimits::new(caps);
                        self.limits.send_if_modified(|current| {
                            let changed = *current != limits;
                            *current = limits;
                            changed
                        })
                    } else {
                        false
                    };
                let change = self.server_config.apply(*event);
                // Snapshots name models from the catalog: the next publication reads it again.
                self.growth.clear();
                // Project-only enablement arrives as `settingsUpdated`; the open picker reloads too.
                if change.providers_changed || change.settings_changed || limits_changed {
                    self.listener.on_providers_changed();
                }
            }
            // Only the desktop follows annotation lists.
            ClientEvent::Annotations { .. } => {}
            ClientEvent::PanelRequest(_) => {}
        }
    }

    /// Applies text that only makes the streaming entry `entry_id` longer. It moves nothing the
    /// header, the run state or the thread list reads, so none of those is worked out again.
    fn grow_thread(
        &mut self,
        thread_id: &str,
        entry_id: String,
        item: OrchestrationV2ThreadStreamItem,
        generation: Option<u64>,
    ) {
        let preview = matches!(item, OrchestrationV2ThreadStreamItem::LivePreview(_));
        let before = self.thread(thread_id).map(|state| state.revision);
        let changed = self
            .engine
            .as_mut()
            .is_some_and(|engine| engine.handle_for(thread_id, generation, item));
        let Some(after) = self.thread(thread_id).map(|state| state.revision) else {
            return;
        };
        if !changed || !self.open_threads.contains(thread_id) {
            return;
        }
        if let Some(growth) = self.growth.get_mut(thread_id)
            && Some(growth.state_revision) == before
        {
            growth.state_revision = after;
            if !growth.items.contains(&entry_id) {
                growth.items.push(entry_id);
            }
        }
        if preview {
            self.coalescer.mark_thread_text(thread_id);
        } else {
            self.coalescer.mark_thread_grown(thread_id);
        }
    }

    /// What the thread list reads from `thread_id`'s record: each subagent record's id, status and
    /// remote child. Empty for a thread with none or not in memory, so it costs nothing for most.
    fn agent_records(
        &self,
        thread_id: &str,
    ) -> Vec<(String, conn_state::TurnItemStatus, Option<(String, String)>)> {
        self.thread(thread_id).map_or_else(Vec::new, |thread| {
            thread
                .current_subagents()
                .map(|r| (r.id.clone(), r.status, r.remote_child.clone()))
                .collect()
        })
    }

    /// The thread as the engine holds it in memory.
    fn thread(&self, id: &str) -> Option<&ThreadState> {
        self.engine.as_ref()?.thread(id)
    }

    /// Opens a thread in the engine: one in memory publishes at once, one on the device
    /// publishes when its window is read ([`PumpControl::FinishOpen`]).
    fn open_in_engine(&mut self, thread_id: &str) {
        let Some(engine) = &mut self.engine else {
            return;
        };
        let in_memory = engine.thread(thread_id).is_some();
        let stored = engine.stored(thread_id);
        conn_client::perf_log!("ffi.open thread={thread_id} warm={in_memory} cached={stored}");
        match engine.open_thread(thread_id) {
            None => {
                self.show_if_open(thread_id);
            }
            Some(pending) => self.finish_open_later(thread_id.to_owned(), pending),
        }
    }

    /// Reads a window off the pump and finishes the open with it ([`PumpControl::FinishOpen`]).
    fn finish_open_later(&mut self, thread_id: String, pending: conn_cache::Pending) {
        self.next_ticket += 1;
        let ticket = self.next_ticket;
        self.opening.insert(thread_id.clone(), ticket);
        let tx = self.ctrl_tx.clone();
        tokio::spawn(async move {
            let reading = Instant::now();
            let window = pending.await.ok().flatten();
            let _ = tx.send(PumpControl::FinishOpen {
                ticket,
                thread_id,
                window,
                read_ms: conn_client::perf::ms_since(reading),
            });
        });
    }

    /// Publishes an open thread at once when there is something to draw.
    fn show_if_open(&mut self, thread_id: &str) -> bool {
        let shown = self.open_threads.contains(thread_id)
            && self
                .thread(thread_id)
                .is_some_and(|state| state.synchronized || !state.entries.is_empty());
        if shown {
            self.coalescer.force_thread(thread_id);
        }
        shown
    }

    /// Lets the kept set follow the shell soon: the first time at once, later after a pause
    /// so a burst of shell events ranks once.
    fn schedule_kept(&mut self) {
        if !self.follow_inventory || self.engine.is_none() || !self.shell.synchronized {
            return;
        }
        if !self.kept_once {
            self.update_kept();
        } else if self.kept_due.is_none() {
            self.kept_due = Some(Instant::now() + KEPT_DEBOUNCE);
        }
    }

    fn update_kept(&mut self) {
        self.kept_due = None;
        if !self.shell.synchronized {
            return;
        }
        if let Some(engine) = &mut self.engine {
            engine.update_kept(&self.shell);
            self.kept_once = true;
        }
    }

    /// The pump's next timer: a coalesced snapshot or a kept-set update.
    fn next_deadline(&self) -> Option<Instant> {
        [self.coalescer.next_deadline(), self.kept_due]
            .into_iter()
            .flatten()
            .min()
    }

    /// Runs the timers that are due.
    fn timers_due(&mut self) {
        if self.kept_due.is_some_and(|due| due <= Instant::now()) {
            self.update_kept();
        }
    }

    fn resubscribe_ended_threads(&mut self) {
        let ready: Vec<String> = self
            .ended_threads
            .iter()
            .filter(|id| self.shell.find_thread(id).is_some())
            .cloned()
            .collect();
        for id in ready {
            self.ended_threads.remove(&id);
            if let Some(engine) = &mut self.engine {
                engine.resubscribe(&id);
            }
        }
    }

    fn begin_older_page(&mut self, reply: oneshot::Sender<Option<conn_state::OlderPageRequest>>) {
        self.shell.retry_older_page();
        let request = self.shell.next_older_page(0, 1);
        if let Some(ref request) = request {
            self.shell.older_page_started(request);
        }
        let _ = reply.send(request);
    }

    fn invalidate_shell(&mut self) {
        self.shell.synchronized = false;
        self.coalescer.reset_shell();
        self.shell_watch.send_replace(self.saved_shell.clone());
        // The inbox's roll-up reads nothing from here until the server's shell is current again.
        self.roll_up_watch.send_replace(None);
    }

    /// Draws the thread list saved on the device until the server's shell arrives.
    fn publish_saved_shell(&mut self, snapshot: FfiShellSnapshot) {
        self.saved_shell = Some(snapshot.clone());
        self.shell_watch.send_replace(Some(snapshot.clone()));
        self.listener.on_shell(snapshot);
        conn_client::perf::shell_cached();
    }

    /// Saves a synchronized thread list for the next launch when it changed and the engine's
    /// interval passed, or at once when `now`. The engine's task serializes it.
    fn save_shell(&mut self, now: bool) {
        if self.shell.synchronized
            && let Some(engine) = &mut self.engine
            && engine.shell_save_due(self.shell.sequence, now)
        {
            engine.save_shell(self.shell.clone());
        }
    }

    fn publish_shell(&mut self, snapshot: FfiShellSnapshot) {
        self.saved_shell = None;
        self.roll_up_watch
            .send_replace(Some(Arc::new(self.shell.clone())));
        self.shell_watch.send_replace(Some(snapshot.clone()));
        self.listener.on_shell(snapshot);
        if std::mem::take(&mut self.perf_shell_pending) {
            conn_client::perf::shell_current();
        }
        if let Some(reply) = self.pending_older_page.take() {
            self.begin_older_page(reply);
        }
    }

    /// Marks the synchronized shell changed: it publishes now, or once its window allows.
    fn mark_shell(&mut self) {
        if self.coalescer.push_shell(Instant::now()) {
            self.publish_current_shell();
        }
    }

    /// Builds the shell snapshot and its run states only when one goes to the app.
    fn publish_current_shell(&mut self) {
        if !self.shell.synchronized {
            return;
        }
        self.sync_shell_run_meta();
        let snapshot = build_shell_snapshot(&self.shell, |id| {
            self.open_threads
                .contains(id)
                .then(|| self.thread(id))
                .flatten()
        });
        self.publish_shell(snapshot);
    }

    fn cancel_history(&mut self, id: &str) {
        if let Some((_, request)) = self.history.remove(id)
            && let Some(engine) = &mut self.engine
        {
            request.finish(engine, id, None);
        }
    }

    fn load_history(&mut self, id: &str, request: History) {
        if !self.open_threads.contains(id) {
            return;
        }
        // Direct navigation supersedes a drag or a previous jump. Repeated edge callbacks
        // while a page is loading do not start a second read.
        if matches!(request, History::Seek { .. }) {
            self.cancel_history(id);
        } else if self.history.contains_key(id) {
            return;
        }
        let Some(engine) = &mut self.engine else {
            return;
        };
        let pending = match &request {
            History::Older => engine.older(id),
            History::Newer => engine.newer(id),
            History::Seek { entry_id, .. } => {
                let present = engine.thread(id).is_some_and(|state| match entry_id {
                    Some(target) => state.entries.iter().any(|entry| entry.id() == target),
                    None => !state.has_newer_history,
                });
                if present {
                    self.history_finished(id, request, true);
                    return;
                }
                match entry_id {
                    Some(target) => engine.seek(id, target),
                    None => engine.latest(id),
                }
            }
        };
        let Some(pending) = pending else {
            self.history_finished(id, request, false);
            return;
        };
        self.next_ticket += 1;
        let ticket = self.next_ticket;
        self.history.insert(id.to_owned(), (ticket, request));
        self.coalescer.mark_thread(id);
        let tx = self.ctrl_tx.clone();
        let thread_id = id.to_owned();
        tokio::spawn(async move {
            let window = pending.await.ok().flatten();
            let _ = tx.send(PumpControl::FinishHistory {
                thread_id,
                ticket,
                window,
            });
        });
    }

    fn history_finished(&mut self, id: &str, request: History, applied: bool) {
        if let History::Seek {
            entry_id,
            request_id,
        } = request
        {
            self.completed_seek.insert(id.to_owned(), request_id);
            if applied && let Some(engine) = &mut self.engine {
                // Invalidated anchors return the live tail.
                let anchor = entry_id.as_deref().filter(|target| {
                    engine.thread(id).is_some_and(|state| {
                        state.entries.iter().any(|entry| entry.id() == *target)
                    })
                });
                engine.set_history_anchor(id, anchor);
            }
        }
        if applied {
            self.history_failed.remove(id);
        } else {
            self.history_failed.insert(id.to_owned());
        }
        self.coalescer.force_thread(id);
    }

    /// Hands over only the text that grew since the last publication, and keeps the published
    /// snapshot current with it. False, with nothing sent, when that is not all that changed or
    /// the new text does not continue what was published: the caller then builds a snapshot.
    fn publish_growth(&mut self, thread_id: &str) -> bool {
        let Some(state) = self.engine.as_ref().and_then(|e| e.thread(thread_id)) else {
            return false;
        };
        let (Some(growth), Some(published)) = (
            self.growth.get_mut(thread_id),
            self.published.get_mut(thread_id),
        ) else {
            return false;
        };
        // An open question quotes the reply before it.
        if growth.state_revision != state.revision || published.pending_question.is_some() {
            return false;
        }
        // Every item is checked before any is applied: a refusal leaves `published` whole.
        let mut grown = Vec::with_capacity(growth.items.len());
        for id in &growth.items {
            // Streaming entries are at the end of the window.
            let Some(index) = published.entries.iter().rposition(|entry| {
                conn_state::visits::entries(1);
                entry.id() == id
            }) else {
                return false;
            };
            let (shown, shown_at) = match &published.entries[index] {
                FfiTimelineEntry::Assistant {
                    markdown,
                    streaming: true,
                    created_at,
                    ..
                } => (markdown, created_at.as_deref()),
                FfiTimelineEntry::Thinking {
                    text,
                    streaming: true,
                    ..
                } => (text, None),
                _ => return false,
            };
            let Some((text, created_at)) = state.streaming_text(id) else {
                return false;
            };
            let Some(added) = text.strip_prefix(shown.as_str()) else {
                return false;
            };
            if !added.is_empty() || created_at != shown_at {
                grown.push((
                    index,
                    shown.len(),
                    added.to_owned(),
                    created_at.map(str::to_owned),
                ));
            }
        }
        growth.items.clear();
        if grown.is_empty() {
            self.stats.skipped_equal += 1;
        }
        for (index, base_length, text, created_at) in grown {
            let entry = &mut published.entries[index];
            match entry {
                FfiTimelineEntry::Assistant {
                    markdown,
                    created_at: at,
                    ..
                } => {
                    markdown.push_str(&text);
                    at.clone_from(&created_at);
                }
                FfiTimelineEntry::Thinking { text: shown, .. } => shown.push_str(&text),
                _ => {}
            }
            let append = FfiThreadAppend {
                thread_id: thread_id.to_owned(),
                base_revision: published.revision,
                revision: next_publication(),
                entry_id: entry.id().to_owned(),
                base_length: base_length as u64,
                text,
                created_at,
            };
            published.revision = append.revision;
            self.stats.appended += 1;
            self.stats.entries += 1;
            self.listener.on_thread_append(append);
        }
        true
    }

    /// Builds an open thread's snapshot of its window's turns, with its pending replies, and
    /// hands it over unless it equals the last one.
    fn publish_thread(&mut self, thread_id: &str) {
        if !self.open_threads.contains(thread_id) {
            return;
        }
        let Some(state) = self
            .engine
            .as_ref()
            .and_then(|engine| engine.thread(thread_id))
        else {
            return;
        };
        let meta = self.resolve_thread_meta(thread_id);
        let mut snapshot =
            build_thread_snapshot(state, meta.as_ref(), self.server_config.catalog());
        self.growth.insert(
            thread_id.to_owned(),
            Growth {
                state_revision: state.revision,
                items: Vec::new(),
            },
        );
        self.stats.projections += 1;
        self.stats.entries += snapshot.entries.len() as u64;
        snapshot.server_clock_offset_ms = self.server_clock_offset_ms;
        snapshot.history_failed = self.history_failed.contains(thread_id);
        snapshot.history_request_id = self.completed_seek.get(thread_id).cloned();
        if let Some(rows) = self.outbox.get(thread_id) {
            let superseded = self.outbox_superseded.remove(thread_id);
            let echoed = crate::outbox::apply(&mut snapshot, rows, superseded);
            if !echoed.is_empty()
                && let Some(tx) = &self.outbox_echoed
            {
                let _ = tx.send((thread_id.to_owned(), echoed));
            }
        }
        if let Some(published) = self.published.get(thread_id) {
            snapshot.revision = published.revision;
            if *published == snapshot {
                self.stats.skipped_equal += 1;
                return;
            }
        }
        snapshot.revision = next_publication();
        self.published
            .insert(thread_id.to_owned(), snapshot.clone());
        self.stats.published += 1;
        let drawn = !snapshot.entries.is_empty() && self.perf_drawn_pending.remove(thread_id);
        self.listener.on_thread(snapshot);
        if drawn {
            let source = self.engine.as_ref().and_then(|e| e.source(thread_id));
            conn_client::perf::open_drawn(thread_id, source.unwrap_or("server"));
        }
    }

    fn flush_due(&mut self) {
        self.flush_due_at(Instant::now());
    }

    fn flush_due_at(&mut self, now: Instant) {
        if self.coalescer.drain_due_shell(now) {
            self.publish_current_shell();
        }
        for thread_id in self.coalescer.drain_due_threads(now) {
            let rebuild = self.coalescer.take_rebuild(&thread_id);
            if rebuild || !self.publish_growth(&thread_id) {
                self.publish_thread(&thread_id);
            }
        }
    }

    /// The offset nearest 0 that the config's `serverTime` allows: the server stamped it between
    /// the request (at the last status change) and now (`recordServerClock`).
    fn record_server_clock(&mut self, server_time: Option<&str>) {
        let received = now_epoch_ms();
        let offset = server_time
            .and_then(conn_state::parse_iso8601_epoch_ms)
            .map_or(0, |server| {
                if server > received {
                    server - received
                } else if server < self.status_changed_at_ms {
                    server - self.status_changed_at_ms
                } else {
                    0
                }
            });
        if offset != self.server_clock_offset_ms {
            self.server_clock_offset_ms = offset;
            for thread_id in &self.open_threads {
                self.coalescer.mark_thread(thread_id);
            }
        }
    }

    /// Handles `first` and what else is queued, up to [`MAX_EVENTS_PER_DRAIN`].
    fn drain_events(&mut self, first: ClientEvent, events: &mut mpsc::Receiver<ClientEvent>) {
        self.handle_event(first);
        for _ in 1..MAX_EVENTS_PER_DRAIN {
            let Ok(more) = events.try_recv() else { break };
            self.handle_event(more);
        }
    }
}

async fn run_pump(
    connection: Connection,
    mut events_rx: mpsc::Receiver<ClientEvent>,
    (mut ctrl_rx, ctrl_tx): (
        mpsc::UnboundedReceiver<PumpControl>,
        mpsc::UnboundedSender<PumpControl>,
    ),
    listener: Arc<dyn CoreListener>,
    thread_runs: Arc<RwLock<HashMap<String, ThreadRunMeta>>>,
    (shell_watch, roll_up_watch, status_watch, limits): (
        watch::Sender<Option<FfiShellSnapshot>>,
        watch::Sender<Option<Arc<ShellState>>>,
        watch::Sender<FfiConnectionStatus>,
        watch::Sender<FfiComposerLimits>,
    ),
    mut identity: SessionIdentity,
) {
    if let Some(session) = identity.reused_session.take() {
        listener.on_bearer_issued(session);
    }
    let mut state = PumpState::new(
        connection,
        ctrl_tx,
        listener,
        thread_runs,
        (shell_watch, roll_up_watch, status_watch, limits),
        identity,
    );

    loop {
        if let Some(deadline) = state.next_deadline() {
            let sleep_until = tokio::time::Instant::from_std(deadline);
            tokio::select! {
                biased;
                maybe_ctrl = ctrl_rx.recv() => {
                    let Some(ctrl) = maybe_ctrl else { break };
                    if !state.handle_control(ctrl) {
                        break;
                    }
                    state.flush_due();
                }
                maybe_event = events_rx.recv() => {
                    let Some(first) = maybe_event else { break };
                    state.drain_events(first, &mut events_rx);
                    state.flush_due();
                    // A steady event stream can keep the timer branch from ever running.
                    state.timers_due();
                }
                () = tokio::time::sleep_until(sleep_until) => {
                    state.flush_due();
                    state.timers_due();
                }
            }
        } else {
            tokio::select! {
                biased;
                maybe_ctrl = ctrl_rx.recv() => {
                    let Some(ctrl) = maybe_ctrl else { break };
                    if !state.handle_control(ctrl) {
                        break;
                    }
                    state.flush_due();
                }
                maybe_event = events_rx.recv() => {
                    let Some(first) = maybe_event else { break };
                    state.drain_events(first, &mut events_rx);
                    state.flush_due();
                    state.timers_due();
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "pump_bench.rs"]
mod pump_bench;

#[cfg(test)]
mod tests {
    use std::sync::{Condvar, Mutex};
    use std::time::Duration;

    use conn_ws::{Exit, FromClient, FromServer, encode_server_frame};
    use futures::{SinkExt, StreamExt};
    use serde_json::json;
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::Message;

    use super::*;
    use crate::types::{FfiTimelineEntry, FfiUserInputAnswerValue};

    #[derive(Default)]
    struct RecordedState {
        statuses: Vec<FfiConnectionStatus>,
        bearers: Vec<FfiSavedSession>,
        shells: Vec<FfiShellSnapshot>,
        threads: Vec<FfiThreadSnapshot>,
        errors: Vec<String>,
        providers_changed: u32,
        deleted: Vec<String>,
    }

    #[derive(Default)]
    struct RecordingListener {
        inner: Mutex<RecordedState>,
        notify: Condvar,
    }

    impl RecordingListener {
        fn wait_for<F>(&self, timeout: Duration, mut pred: F) -> bool
        where
            F: FnMut(&RecordedState) -> bool,
        {
            let deadline = Instant::now() + timeout;
            let mut guard = self.inner.lock().expect("listener mutex not poisoned");
            while !pred(&guard) {
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    return false;
                };
                let (next, wait_res) = self
                    .notify
                    .wait_timeout(guard, remaining)
                    .expect("listener condvar not poisoned");
                guard = next;
                if wait_res.timed_out() {
                    return pred(&guard);
                }
            }
            true
        }
    }

    impl CoreListener for RecordingListener {
        fn on_status(&self, status: FfiConnectionStatus) {
            let mut guard = self.inner.lock().expect("listener mutex not poisoned");
            guard.statuses.push(status);
            self.notify.notify_all();
        }

        fn on_bearer_issued(&self, session: FfiSavedSession) {
            let mut guard = self.inner.lock().expect("listener mutex not poisoned");
            guard.bearers.push(session);
            self.notify.notify_all();
        }

        fn on_shell(&self, snapshot: FfiShellSnapshot) {
            let mut guard = self.inner.lock().expect("listener mutex not poisoned");
            guard.shells.push(snapshot);
            self.notify.notify_all();
        }

        fn on_thread_append(&self, _append: FfiThreadAppend) {}

        fn on_thread(&self, snapshot: FfiThreadSnapshot) {
            let mut guard = self.inner.lock().expect("listener mutex not poisoned");
            guard.threads.push(snapshot);
            self.notify.notify_all();
        }

        fn on_error(&self, message: String) {
            let mut guard = self.inner.lock().expect("listener mutex not poisoned");
            guard.errors.push(message);
            self.notify.notify_all();
        }

        fn on_providers_changed(&self) {
            let mut guard = self.inner.lock().expect("listener mutex not poisoned");
            guard.providers_changed += 1;
            self.notify.notify_all();
        }

        fn on_thread_deleted(&self, thread_id: String) {
            let mut guard = self.inner.lock().expect("listener mutex not poisoned");
            guard.deleted.push(thread_id);
            self.notify.notify_all();
        }
    }

    /// Opens the device database a session would open, in a fresh directory.
    fn enable_engine(core: &ConnCore) -> Result<tempfile::TempDir, Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        futures::executor::block_on(
            core.prepare_offline(dir.path().to_string_lossy().into_owned(), "env".into()),
        )?;
        Ok(dir)
    }

    /// The reviewer's gap: a device database that will not open leaves threads in memory, and
    /// a reply must not be "saved" there. Without a file there is no outbox: an offline reply is
    /// refused and the caller keeps its draft. With the file, the same reply is saved offline.
    #[test]
    fn a_reply_is_only_saved_when_the_device_database_is_on_disk() {
        let reply = || FfiComposerTarget::Reply {
            thread_id: "thread-1".to_owned(),
            mode: FfiSendMode::Auto,
        };
        let offline = || {
            ConnCore::connect(
                "http://127.0.0.1:9".to_owned(),
                FfiCredential::Bearer {
                    token: "test-bearer".to_owned(),
                },
                Arc::new(RecordingListener::default()),
            )
            .unwrap_or_else(|e| panic!("{e:?}"))
        };

        let core = offline();
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        // A folder where the database file should be: it cannot open.
        std::fs::create_dir_all(dir.path().join(LOCAL_DATABASE).join("blocked"))
            .unwrap_or_else(|e| panic!("{e}"));
        futures::executor::block_on(
            core.prepare_offline(dir.path().to_string_lossy().into_owned(), "env".into()),
        )
        .unwrap_or_else(|e| panic!("{e:?}"));
        assert!(
            core.durable().is_none(),
            "no outbox on an in-memory database"
        );
        let refused = futures::executor::block_on(core.submit_composer(
            reply(),
            "key-1".to_owned(),
            "Synthetic reply".to_owned(),
            Vec::new(),
        ));
        assert!(
            refused.is_err(),
            "offline without a saved copy: the draft stays"
        );

        let core = offline();
        let _cache = enable_engine(&core).unwrap_or_else(|e| panic!("{e}"));
        assert!(core.durable().is_some());
        let saved = futures::executor::block_on(core.submit_composer(
            reply(),
            "key-2".to_owned(),
            "Synthetic reply".to_owned(),
            Vec::new(),
        ));
        assert_eq!(
            saved.ok().as_deref(),
            Some("thread-1"),
            "saved on disk, offline"
        );
    }

    #[test]
    fn rejects_invalid_server_urls() {
        let listener = Arc::new(RecordingListener::default());
        let err = ConnCore::connect(
            "not-a-url".to_owned(),
            FfiCredential::Bearer {
                token: "tok".to_owned(),
            },
            listener.clone(),
        )
        .expect_err("invalid url must fail");
        assert!(
            matches!(err, FfiError::InvalidUrl { .. }),
            "expected InvalidUrl, got {err:?}"
        );

        let err = ConnCore::connect(
            "ftp://example.com".to_owned(),
            FfiCredential::Bearer {
                token: "tok".to_owned(),
            },
            listener,
        )
        .expect_err("non-http scheme must fail");
        assert!(
            matches!(err, FfiError::InvalidUrl { .. }),
            "expected InvalidUrl for ftp scheme, got {err:?}"
        );
    }

    #[test]
    fn pull_request_refuses_partial_revision_pairs() {
        const BASE: &str = "0123456789abcdef0123456789abcdef01234567";
        const HEAD: &str = "89abcdef0123456789abcdef0123456789abcdef";
        let sha256 = "a".repeat(64);
        let core = ConnCore::connect(
            "http://127.0.0.1:9".to_owned(),
            FfiCredential::Bearer {
                token: "tok".to_owned(),
            },
            Arc::new(RecordingListener::default()),
        )
        .expect("core");
        let base_input = json!({"projectId": "p", "repository": "o/r", "number": 7,
            "verdict": "comment", "body": "", "comments": [],
            "changeType": "modified", "oldPath": "a", "newPath": "a"});
        let with = |pair: &[(&str, serde_json::Value)]| {
            let mut input = base_input.clone();
            for (key, value) in pair {
                input[*key] = value.clone();
            }
            input
        };
        let refused = [
            with(&[]),
            with(&[("baseSha", json!(BASE))]),
            with(&[("headSha", json!(HEAD))]),
            with(&[("baseSha", json!(BASE)), ("headSha", json!(&HEAD[..7]))]),
            with(&[("baseSha", json!(&BASE[..39])), ("headSha", json!(HEAD))]),
            with(&[
                ("baseSha", json!(BASE.to_uppercase())),
                ("headSha", json!(HEAD)),
            ]),
            with(&[
                ("baseSha", json!(BASE)),
                ("headSha", json!(format!("{HEAD}0"))),
            ]),
            with(&[("baseSha", json!(BASE)), ("headSha", json!("g".repeat(40)))]),
            with(&[("baseSha", json!(BASE)), ("headSha", json!(null))]),
            with(&[("baseSha", json!(BASE)), ("headSha", json!(40))]),
            json!([BASE, HEAD]),
        ];
        for operation in [
            FfiPullRequestOperation::Diff,
            FfiPullRequestOperation::DiffFileContents,
            FfiPullRequestOperation::SubmitReview,
        ] {
            assert!(operation.requires_revision_pair());
            for input in &refused {
                let err =
                    futures::executor::block_on(core.pull_request(operation, input.to_string()))
                        .expect_err("a partial or malformed pair must be refused before sending");
                assert!(
                    matches!(err, FfiError::InvalidInput { .. }),
                    "{operation:?} {input}: expected InvalidInput, got {err:?}"
                );
            }
        }
        for operation in [
            FfiPullRequestOperation::List,
            FfiPullRequestOperation::Detail,
            FfiPullRequestOperation::Activity,
            FfiPullRequestOperation::ListStats,
            FfiPullRequestOperation::Checks,
        ] {
            assert!(!operation.requires_revision_pair());
        }
        assert!(
            require_revision_pair(&with(&[("baseSha", json!(BASE)), ("headSha", json!(HEAD))]))
                .is_ok()
        );
        assert!(
            require_revision_pair(&with(&[
                ("baseSha", json!(sha256)),
                ("headSha", json!(HEAD))
            ]))
            .is_ok()
        );
    }

    async fn accept_test_upload(listener: &TcpListener) -> std::io::Result<()> {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        let (stream, _) = listener.accept().await?;
        let mut http = BufReader::new(stream);
        let mut header = String::new();
        while !header.ends_with("\r\n\r\n") {
            assert_ne!(
                http.read_line(&mut header).await?,
                0,
                "incomplete upload headers"
            );
        }
        let mut body = [0; b"test file".len()];
        http.read_exact(&mut body).await?;
        assert_eq!(&body, b"test file", "wrong staged bytes");
        http.get_mut()
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
            .await
    }

    struct MockRpcCall {
        tag: String,
        payload: serde_json::Value,
    }

    #[test]
    #[expect(
        clippy::panic_in_result_fn,
        reason = "test uses assert! for diffs while propagating setup errors with ?"
    )]
    fn end_to_end_mock_server_streams_shell_thread_and_dispatches_all_commands()
    -> Result<(), Box<dyn std::error::Error>> {
        let server_rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let snapshot_raw = conn_state_testkit::synthetic_thread_snapshot_json(
            conn_state_testkit::SyntheticThread {
                turns: 1,
                commands_per_turn: 1,
                command_output_bytes: 24,
                assistant_bytes: 32,
            },
        );
        let mut snapshot_val: serde_json::Value = serde_json::from_str(&snapshot_raw)?;
        snapshot_val["projection"]["thread"]["id"] = json!("thread-1");
        snapshot_val["projection"]["thread"]["title"] = json!("Synthetic Title");
        snapshot_val["projection"]["thread"]["branch"] = json!("feat/ios");
        snapshot_val["projection"]["thread"]["modelSelection"] =
            json!({ "instanceId": "claudeAgent", "model": "claude-sonnet-4-5" });
        // Mark the existing synthetic run as active so Steer/Queue dispatch modes and
        // active_run_id are exercised against a contract-valid OrchestrationV2Run object.
        if let Some(run) = snapshot_val["projection"]["runs"]
            .as_array_mut()
            .and_then(|runs| runs.first_mut())
        {
            run["id"] = json!("run-active-1");
            run["status"] = json!("running");
            run["completedAt"] = serde_json::Value::Null;
        }

        let launch_projection = snapshot_val["projection"].clone();

        let config: serde_json::Value = serde_json::from_str(include_str!(
            "../../conn-state/tests/fixtures/server-config-snapshot.json"
        ))?;
        let (ack_dispatch, mut resume_dispatch) = oneshot::channel();
        let (addr, calls_rx) = server_rt.block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let addr = listener.local_addr()?;
            let (calls_tx, calls_rx) = mpsc::unbounded_channel::<MockRpcCall>();
            tokio::spawn(async move {
                let mut ws = loop {
                    let Ok((tcp, _)) = listener.accept().await else {
                        return;
                    };
                    if let Ok(ws) = tokio_tungstenite::accept_async(tcp).await {
                        break ws;
                    }
                };
                while let Some(Ok(Message::Text(text))) = ws.next().await {
                    let Ok(frames) = conn_ws::decode_client_message(&text) else {
                        continue;
                    };
                    for frame in frames {
                        let FromClient::Request(req) = frame else {
                            continue;
                        };
                        match req.tag.as_str() {
                            "subscribeServerConfig" => {
                                let chunk = FromServer::Chunk {
                                    request_id: req.id,
                                    values: vec![config.clone()],
                                };
                                ws.send(Message::Text(encode_server_frame(&chunk).into()))
                                    .await
                                    .unwrap();
                            }
                            "attachments.createUploadUrl" => {
                                let slot = FromServer::Exit {
                                    request_id: req.id,
                                    exit: Exit::success(json!({
                                        "attachmentId": "pending-test",
                                        "relativeUrl": "/upload",
                                        "expiresAt": 1000
                                    })),
                                };
                                ws.send(Message::Text(encode_server_frame(&slot).into()))
                                    .await
                                    .unwrap();
                                accept_test_upload(&listener).await.unwrap();
                            }
                            "orchestration.subscribeShell" => {
                                let chunk = FromServer::Chunk {
                                    request_id: req.id,
                                    values: vec![
                                        json!({
                                            "kind": "snapshot",
                                            "snapshot": {
                                                "schemaVersion": 1,
                                                "snapshotSequence": 1,
                                                "projects": [{
                                                    "id": "p1",
                                                    "title": "Demo",
                                                    "workspaceRoot": "/tmp/demo",
                                                    "defaultModelSelection": {
                                                        "instanceId": "claudeAgent",
                                                        "model": "claude-sonnet-4-5"
                                                    },
                                                    "scripts": [],
                                                    "createdAt": "2026-11-22T10:00:00Z",
                                                    "updatedAt": "2026-11-22T10:00:00Z",
                                                    "archivedAt": null
                                                }],
                                                "threads": [],
                                                "archivedThreads": []
                                            }
                                        }),
                                        json!({ "kind": "synchronized" }),
                                    ],
                                };
                                let _ = ws
                                    .send(Message::Text(encode_server_frame(&chunk).into()))
                                    .await;
                            }
                            "orchestration.subscribeThread" => {
                                let req_tid = req.payload["threadId"]
                                    .as_str()
                                    .unwrap_or("thread-1")
                                    .to_owned();
                                let mut snap = snapshot_val.clone();
                                snap["projection"]["thread"]["id"] = json!(req_tid);
                                let chunk = FromServer::Chunk {
                                    request_id: req.id,
                                    values: vec![snap, json!({ "kind": "synchronized" })],
                                };
                                let _ = ws
                                    .send(Message::Text(encode_server_frame(&chunk).into()))
                                    .await;
                            }
                            "orchestration.launchThread" => {
                                let _ = calls_tx.send(MockRpcCall {
                                    tag: req.tag.clone(),
                                    payload: req.payload.clone(),
                                });
                                let new_id = req.payload["threadId"]
                                    .as_str()
                                    .unwrap_or("launched-1")
                                    .to_owned();
                                let mut proj = launch_projection.clone();
                                proj["thread"]["id"] = json!(new_id);
                                proj["thread"]["title"] = req.payload["title"].clone();
                                let reply = FromServer::Exit {
                                    request_id: req.id,
                                    exit: Exit::success(json!({
                                        "threadId": new_id,
                                        "projection": proj,
                                        "resumed": false,
                                        "sequence": 42
                                    })),
                                };
                                let _ = ws
                                    .send(Message::Text(encode_server_frame(&reply).into()))
                                    .await;
                            }
                            "orchestration.dispatchCommand" | "secrets.answerRequest" => {
                                let _ = calls_tx.send(MockRpcCall {
                                    tag: req.tag.clone(),
                                    payload: req.payload.clone(),
                                });
                                let disconnect =
                                    req.payload["commandId"] == "disconnect-after-dispatch";
                                if disconnect {
                                    (&mut resume_dispatch).await.unwrap();
                                }
                                let reply = FromServer::Exit {
                                    request_id: req.id,
                                    exit: Exit::success(json!({ "ok": true })),
                                };
                                let _ = ws
                                    .send(Message::Text(encode_server_frame(&reply).into()))
                                    .await;
                                if disconnect {
                                    ws.close(None).await.unwrap();
                                    return;
                                }
                            }
                            _ => {}
                        }
                    }
                }
            });
            Ok::<_, std::io::Error>((addr, calls_rx))
        })?;

        // Drive server_rt in a background thread so the current thread stays non-Tokio.
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let server_thread = std::thread::spawn(move || {
            server_rt.block_on(async {
                let _ = stop_rx.await;
            });
        });

        let listener = Arc::new(RecordingListener::default());
        let core = ConnCore::connect(
            format!("http://{addr}"),
            FfiCredential::Bearer {
                token: "test-bearer".to_owned(),
            },
            listener.clone(),
        )?;
        let _cache = enable_engine(&core)?;

        assert!(
            listener.wait_for(Duration::from_secs(5), |s| {
                s.shells
                    .last()
                    .is_some_and(|sh| sh.synchronized && sh.projects.len() == 1)
            }),
            "must receive synchronized shell snapshot"
        );

        assert!(
            listener
                .inner
                .lock()
                .expect("listener lock")
                .shells
                .iter()
                .all(|s| s.synchronized),
            "partial inventory reached the iOS listener"
        );

        core.open_thread("thread-1".to_owned());
        assert!(
            listener.wait_for(Duration::from_secs(5), |s| {
                s.threads.last().is_some_and(|th| {
                    th.thread_id == "thread-1" && th.entries.len() == 3 && th.working
                })
            }),
            "open_thread must emit thread snapshot with 3 entries and active run"
        );
        {
            let guard = listener.inner.lock().expect("listener lock");
            let latest = guard.threads.last().expect("thread snapshot present");
            assert!(
                matches!(latest.entries[0], FfiTimelineEntry::User { .. }),
                "first timeline entry is User"
            );
            assert_eq!(latest.active_run_id.as_deref(), Some("run-active-1"));
            assert_eq!(latest.title.as_deref(), Some("Synthetic Title"));
            assert_eq!(latest.branch.as_deref(), Some("feat/ios"));
            assert_eq!(latest.model_label.as_deref(), Some("claude-sonnet-4-5"));
        }

        // All async actions must work from a non-Tokio executor (just like Swift concurrency).
        assert!(
            tokio::runtime::Handle::try_current().is_err(),
            "test thread must have no ambient Tokio runtime"
        );

        let mut calls_rx = calls_rx;
        let mut next_call = || {
            calls_rx
                .try_recv()
                .expect("server must receive expected RPC call")
        };

        // 1. send_message Auto while working -> queue_after_active (matches desktop default).
        futures::executor::block_on(core.send_message(
            "thread-1".to_owned(),
            "Auto while working".to_owned(),
            FfiSendMode::Auto,
        ))?;
        let call = next_call();
        assert_eq!(call.tag, "orchestration.dispatchCommand");
        assert_eq!(call.payload["type"], json!("message.dispatch"));
        assert_eq!(
            call.payload["dispatchMode"]["type"],
            json!("queue_after_active")
        );

        // 2. send_message Steer while working -> steer_active with active_run_id.
        futures::executor::block_on(core.send_message(
            "thread-1".to_owned(),
            "Steer now".to_owned(),
            FfiSendMode::Steer,
        ))?;
        let call = next_call();
        assert_eq!(call.payload["dispatchMode"]["type"], json!("steer_active"));
        assert_eq!(
            call.payload["dispatchMode"]["targetRunId"],
            json!("run-active-1")
        );

        // 3. send_message Queue while working -> queue_after_active.
        futures::executor::block_on(core.send_message(
            "thread-1".to_owned(),
            "Queue explicit".to_owned(),
            FfiSendMode::Queue,
        ))?;
        let call = next_call();
        assert_eq!(
            call.payload["dispatchMode"]["type"],
            json!("queue_after_active")
        );

        // 4. send_message on idle unknown thread -> start_immediately.
        futures::executor::block_on(core.send_message(
            "thread-idle".to_owned(),
            "Start now".to_owned(),
            FfiSendMode::Auto,
        ))?;
        let call = next_call();
        assert_eq!(
            call.payload["dispatchMode"]["type"],
            json!("start_immediately")
        );

        // 5. respond_approval
        futures::executor::block_on(core.respond_approval(
            "thread-1".to_owned(),
            "req-ap-1".to_owned(),
            FfiApprovalDecision::AcceptForSession,
        ))?;
        let call = next_call();
        assert_eq!(call.payload["type"], json!("runtime-request.respond"));
        assert_eq!(call.payload["requestId"], json!("req-ap-1"));
        assert_eq!(call.payload["decision"], json!("acceptForSession"));

        // 6. respond_user_input (single + multi answers)
        futures::executor::block_on(core.respond_user_input(
            "thread-1".to_owned(),
            "req-ui-1".to_owned(),
            vec![
                FfiUserInputSubmission {
                    question_id: "q1".to_owned(),
                    value: FfiUserInputAnswerValue::Single {
                        value: "swiftui".to_owned(),
                    },
                },
                FfiUserInputSubmission {
                    question_id: "q2".to_owned(),
                    value: FfiUserInputAnswerValue::Multi {
                        values: vec!["fmt".to_owned(), "clippy".to_owned()],
                    },
                },
            ],
        ))?;
        let call = next_call();
        assert_eq!(call.payload["type"], json!("runtime-request.respond"));
        assert_eq!(call.payload["requestId"], json!("req-ui-1"));
        assert_eq!(call.payload["answers"]["q1"], json!("swiftui"));
        assert_eq!(call.payload["answers"]["q2"], json!(["fmt", "clippy"]));

        // 7. dismiss_user_input
        futures::executor::block_on(
            core.dismiss_user_input("thread-1".to_owned(), "req-ui-2".to_owned()),
        )?;
        let call = next_call();
        assert_eq!(call.payload["type"], json!("thread.user-input.dismiss"));
        assert_eq!(call.payload["requestId"], json!("req-ui-2"));

        // 8. answer_secret_request (save + blank reject + decline)
        let blank_err = futures::executor::block_on(core.answer_secret_request(
            "thread-1".to_owned(),
            "item-sec-1".to_owned(),
            Some("   ".to_owned()),
        ))
        .expect_err("blank secret must be rejected");
        assert!(matches!(blank_err, FfiError::InvalidInput { .. }));

        futures::executor::block_on(core.answer_secret_request(
            "thread-1".to_owned(),
            "item-sec-1".to_owned(),
            Some("  tok-123 ".to_owned()),
        ))?;
        let call = next_call();
        assert_eq!(call.tag, "secrets.answerRequest");
        assert_eq!(call.payload["turnItemId"], json!("item-sec-1"));
        assert_eq!(
            call.payload["answer"],
            json!({ "type": "save", "secret": "tok-123" })
        );

        futures::executor::block_on(core.answer_secret_request(
            "thread-1".to_owned(),
            "item-sec-2".to_owned(),
            None,
        ))?;
        let call = next_call();
        assert_eq!(call.tag, "secrets.answerRequest");
        assert_eq!(call.payload["answer"], json!({ "type": "decline" }));

        // 9. stop_thread
        futures::executor::block_on(core.stop_thread("thread-1".to_owned()))?;
        let call = next_call();
        assert_eq!(call.payload["type"], json!("thread.stop"));
        assert_eq!(call.payload["threadId"], json!("thread-1"));
        assert_eq!(call.payload["stopDelegatedTasks"], json!(false));

        // 10. settle_thread (true and false)
        futures::executor::block_on(core.settle_thread("thread-1".to_owned(), true))?;
        let call = next_call();
        assert_eq!(call.payload["type"], json!("thread.settle"));

        futures::executor::block_on(core.settle_thread("thread-1".to_owned(), false))?;
        let call = next_call();
        assert_eq!(call.payload["type"], json!("thread.unsettle"));
        assert_eq!(call.payload["reason"], json!("user"));

        // 11. pin_thread (true and false)
        futures::executor::block_on(core.pin_thread("thread-1".to_owned(), true))?;
        let call = next_call();
        assert_eq!(call.payload["type"], json!("thread.pin"));

        futures::executor::block_on(core.pin_thread("thread-1".to_owned(), false))?;
        let call = next_call();
        assert_eq!(call.payload["type"], json!("thread.unpin"));

        // 12. rename_thread
        futures::executor::block_on(
            core.rename_thread("thread-1".to_owned(), "Renamed".to_owned()),
        )?;
        let call = next_call();
        assert_eq!(call.payload["type"], json!("thread.metadata.update"));
        assert_eq!(call.payload["title"], json!("Renamed"));

        // 13. mark_thread_unread
        futures::executor::block_on(core.mark_thread_unread("thread-1".to_owned()))?;
        let call = next_call();
        assert_eq!(call.payload["type"], json!("thread.mark-unread"));

        // 14. delete_thread
        futures::executor::block_on(core.delete_thread("thread-1".to_owned()))?;
        let call = next_call();
        assert_eq!(call.payload["type"], json!("thread.delete"));

        // 14b. Queued messages: Send now steers the active run, or starts the run when idle.
        futures::executor::block_on(
            core.send_queued_now("thread-1".to_owned(), "run-queued-1".to_owned()),
        )?;
        let call = next_call();
        assert_eq!(
            call.payload["type"],
            json!("queued-message.promote-to-steer")
        );
        assert_eq!(call.payload["queuedRunId"], json!("run-queued-1"));
        assert_eq!(call.payload["targetRunId"], json!("run-active-1"));

        futures::executor::block_on(
            core.send_queued_now("thread-idle".to_owned(), "run-queued-2".to_owned()),
        )?;
        let call = next_call();
        assert_eq!(call.payload["type"], json!("queued-run.start"));
        assert_eq!(call.payload["runId"], json!("run-queued-2"));

        futures::executor::block_on(
            core.cancel_queued_message("thread-1".to_owned(), "run-queued-1".to_owned()),
        )?;
        let call = next_call();
        assert_eq!(call.payload["type"], json!("queued-run.cancel"));
        assert_eq!(call.payload["threadId"], json!("thread-1"));
        assert_eq!(call.payload["runId"], json!("run-queued-1"));

        // Unchanged files stay off the command, so the server keeps them.
        futures::executor::block_on(core.edit_queued_message(
            "thread-1".to_owned(),
            "run-queued-1".to_owned(),
            "  Edited text ".to_owned(),
            None,
            Vec::new(),
        ))?;
        let call = next_call();
        assert_eq!(call.payload["type"], json!("queued-run.edit"));
        assert_eq!(call.payload["runId"], json!("run-queued-1"));
        assert_eq!(call.payload["text"], json!("Edited text"));
        assert!(
            call.payload.get("attachments").is_none(),
            "{}",
            call.payload
        );

        let blank = futures::executor::block_on(core.edit_queued_message(
            "thread-1".to_owned(),
            "run-queued-1".to_owned(),
            "   ".to_owned(),
            None,
            Vec::new(),
        ))
        .expect_err("blank queued text must be refused before dispatch");
        assert!(matches!(blank, FfiError::InvalidInput { .. }));
        // Changing the files of a run the thread doesn't hold as queued is refused, not sent.
        let gone = futures::executor::block_on(core.edit_queued_message(
            "thread-1".to_owned(),
            "run-not-queued".to_owned(),
            "Edited".to_owned(),
            Some(Vec::new()),
            Vec::new(),
        ))
        .expect_err("a run that left the queue can't drop files");
        assert!(matches!(gone, FfiError::InvalidInput { .. }));
        // Step 15 expects `launchThread` next, so a refused edit that still dispatched fails there.

        // 15. launch_thread: uses project's default model, applies projection, subscribes & emits.
        let launched_id = futures::executor::block_on(
            core.launch_thread("p1".to_owned(), "Build the iOS theme bridge".to_owned()),
        )?;
        let call = next_call();
        assert_eq!(call.tag, "orchestration.launchThread");
        assert_eq!(call.payload["projectId"], json!("p1"));
        assert_eq!(call.payload["threadId"], json!(launched_id));
        assert_eq!(
            call.payload["modelSelection"]["model"],
            json!("claude-sonnet-4-5")
        );
        assert_eq!(call.payload["runtimeMode"], json!("full-access"));
        assert_eq!(call.payload["interactionMode"], json!("default"));
        assert_eq!(call.payload["workspaceStrategy"], json!({ "type": "root" }));
        assert_eq!(
            call.payload["initialMessage"]["text"],
            json!("Build the iOS theme bridge")
        );
        assert!(
            listener.wait_for(Duration::from_secs(5), |s| {
                s.threads
                    .iter()
                    .any(|th| th.thread_id == launched_id && !th.entries.is_empty())
            }),
            "launch_thread must apply projection and emit thread snapshot"
        );

        let file = tempfile::NamedTempFile::new()?;
        std::fs::write(file.path(), b"test file")?;
        assert!(core.published_shell().is_some());
        // The reply is saved in the device outbox before submit returns; its delivery task
        // dispatches it afterwards, with the draft's key as its commandId.
        let sent = core.runtime_handle.block_on(async {
            tokio::time::timeout(
                Duration::from_secs(5),
                core.submit_composer(
                    FfiComposerTarget::Reply {
                        thread_id: launched_id.clone(),
                        mode: FfiSendMode::Queue,
                    },
                    "disconnect-after-dispatch".into(),
                    String::new(),
                    vec![FfiComposerFile {
                        id: "test-file".into(),
                        path: file.path().to_string_lossy().into_owned(),
                        name: "test.txt".into(),
                        mime_type: "text/plain".into(),
                    }],
                ),
            )
            .await
        })??;
        assert_eq!(sent, launched_id);
        core.runtime_handle.block_on(async {
            let call = tokio::time::timeout(Duration::from_secs(5), calls_rx.recv())
                .await
                .expect("the outbox dispatches the saved reply");
            assert_eq!(
                call.unwrap().payload["commandId"],
                "disconnect-after-dispatch"
            );
        });
        // The server acknowledges, then drops the socket.
        ack_dispatch.send(()).unwrap();
        assert!(
            listener.wait_for(Duration::from_secs(5), |s| matches!(
                s.statuses.last(),
                Some(FfiConnectionStatus::Reconnecting { .. })
            )),
            "server must disconnect after acknowledging the message"
        );

        core.close_thread("thread-1".to_owned());
        core.close_thread(launched_id);
        let _ = stop_tx.send(());
        let _ = server_thread.join();
        assert!(listener.wait_for(Duration::from_secs(5), |state| {
            state
                .statuses
                .iter()
                .any(|s| matches!(s, FfiConnectionStatus::Reconnecting { .. }))
        }));
        assert!(
            core.published_shell().is_none(),
            "a previously queued iOS callback must not read the lost socket's shell"
        );
        core.disconnect();
        Ok(())
    }
    fn provider_json(id: &str, extra: serde_json::Value) -> serde_json::Value {
        let mut value = json!({
            "instanceId": id,
            "driver": "codex",
            "displayName": id,
            "enabled": true,
            "installed": true,
            "status": "ready",
            "auth": { "status": "authenticated" },
            "checkedAt": "2026-11-24T00:00:00Z",
            "models": [
                { "slug": "model-a", "name": "Model A", "isCustom": false },
                { "slug": "model-b", "name": "Model B", "isCustom": false },
            ],
        });
        if let (Some(target), Some(extra)) = (value.as_object_mut(), extra.as_object()) {
            for (key, field) in extra {
                target.insert(key.clone(), field.clone());
            }
        }
        value
    }

    /// Project `p1` toggles its second Codex account. Project `p2` uses that account and Antigravity.
    fn picker_settings(base: &serde_json::Value, codex_work_in_p1: bool) -> serde_json::Value {
        let mut settings = base.clone();
        settings["providerInstances"] = json!({
            "codex": { "driver": "codex", "enabled": true },
            "codex_work": { "driver": "codex", "enabled": true },
            "ag-work": { "driver": "antigravity", "enabled": true },
        });
        settings["providerModelPreferences"] = json!({
            "codex_work": {"hiddenModels":["model-a"]}
        });
        settings["projectSettingsOverrides"] = json!({
            "p1": { "providerInstances": {
                "codex_work": { "enabled": codex_work_in_p1 },
                "ag-work": { "enabled": false }
            }},
            "p2": { "providerInstances": { "codex": { "enabled": false } } },
        });
        settings
    }

    struct PickerServer {
        core: Arc<ConnCore>,
        listener: Arc<RecordingListener>,
        calls_rx: mpsc::UnboundedReceiver<MockRpcCall>,
        _cache: tempfile::TempDir,
        _server: tokio::runtime::Runtime,
    }

    impl PickerServer {
        fn open(&self, id: &str) {
            self.core.open_thread(id.into());
            assert!(
                self.listener.wait_for(Duration::from_secs(5), |s| {
                    s.providers_changed > 0
                        && s.threads.iter().any(|t| {
                            t.thread_id == id
                                && t.synchronized
                                && !t.working
                                && t.entries.is_empty() == (id == "switch-new")
                        })
                }),
                "picker projection arrived for {id}"
            );
        }
    }

    fn switch_projection(projection: &mut serde_json::Value, thread_id: &str) {
        // Drop the synthetic fixture's live provider session and in-progress attempt.
        for key in ["attempts", "nodes", "providerSessions", "providerThreads"] {
            projection[key] = json!([]);
        }
        projection["thread"]["activeProviderThreadId"] = serde_json::Value::Null;
        let selection = json!({"instanceId":"ag-work", "model":"model-a"});
        projection["thread"]["projectId"] = json!("p2");
        projection["thread"]["providerInstanceId"] = json!("ag-work");
        projection["thread"]["modelSelection"] = selection.clone();
        if thread_id == "switch-new" {
            for key in ["runs", "messages", "visibleTurnItems"] {
                projection[key] = json!([]);
            }
        } else {
            projection["runs"] = json!([{
                "id": projection["runs"][0]["id"], "threadId": thread_id, "ordinal": 1,
                "providerInstanceId": "ag-work", "modelSelection": selection,
                "userMessageId": projection["messages"][0]["id"], "status": "completed",
                "requestedAt": "2026-11-24T00:00:00Z", "completedAt": "2026-11-24T00:01:00Z"
            }]);
        }
    }

    fn picker_server() -> Result<PickerServer, Box<dyn std::error::Error>> {
        picker_server_with_accounts(
            provider_json("codex", json!({})),
            provider_json("codex_work", json!({})),
        )
    }

    fn picker_server_with_accounts(
        codex: serde_json::Value,
        work: serde_json::Value,
    ) -> Result<PickerServer, Box<dyn std::error::Error>> {
        let server_rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()?;
        let mut config: serde_json::Value = serde_json::from_str(include_str!(
            "../../conn-state/tests/fixtures/server-config-snapshot.json"
        ))?;
        let base_settings = config["config"]["settings"].clone();
        config["config"]["providers"] = json!([
            codex,
            work,
            provider_json("ag-work", json!({"driver": "antigravity"}))
        ]);
        config["config"]["settings"] = picker_settings(&base_settings, false);
        let settings_updated = json!({
            "version": 1,
            "type": "settingsUpdated",
            "payload": { "settings": picker_settings(&base_settings, true) },
        });
        let mut thread_snapshot: serde_json::Value =
            serde_json::from_str(&conn_state_testkit::synthetic_thread_snapshot_json(
                conn_state_testkit::SyntheticThread {
                    turns: 1,
                    commands_per_turn: 1,
                    command_output_bytes: 8,
                    assistant_bytes: 8,
                },
            ))?;
        thread_snapshot["projection"]["thread"]["projectId"] = json!("p1");
        thread_snapshot["projection"]["thread"]["providerInstanceId"] = json!("codex");
        thread_snapshot["projection"]["thread"]["modelSelection"] =
            json!({ "instanceId": "codex", "model": "model-a" });
        thread_snapshot["projection"]["thread"]["worktreePath"] = serde_json::Value::Null;
        let mut deleted: serde_json::Value = serde_json::from_str(include_str!(
            "../../conn-state/tests/fixtures/thread_deleted_replay.json"
        ))?;
        deleted["item"]["sequence"] = json!(1_000_000);
        deleted["item"]["event"]["payload"]["id"] = json!("t-del");
        let deleted_item = deleted["item"].clone();
        // `thread.model-selection-updated` for t-link: model A becomes model B.
        let mut switched = deleted["item"].clone();
        switched["sequence"] = json!(2_000_000);
        switched["event"]["id"] = json!("event:switch");
        switched["event"]["type"] = json!("thread.model-selection-updated");
        let mut switched_thread = thread_snapshot["projection"]["thread"].clone();
        switched_thread["id"] = json!("t-link");
        switched_thread["modelSelection"] = json!({ "instanceId": "codex", "model": "model-b" });
        switched["event"]["payload"] = switched_thread;
        switched["event"]["threadId"] = json!("t-link");
        let pending_reply = json!({ "providers": [provider_json("codex", json!({
            "workspaceSnapshots": [{
                "cwd": "/tmp/demo",
                "checkedAt": "2026-11-24T00:00:00Z",
                "slashCommands": [],
                "skills": [],
                "modelsPending": true,
            }],
        }))] });

        let (addr, calls_rx) = server_rt.block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let addr = listener.local_addr()?;
            let (calls_tx, calls_rx) = mpsc::unbounded_channel::<MockRpcCall>();
            tokio::spawn(async move {
                let mut ws = loop {
                    let Ok((tcp, _)) = listener.accept().await else {
                        return;
                    };
                    if let Ok(ws) = tokio_tungstenite::accept_async(tcp).await {
                        break ws;
                    }
                };
                let mut config_request = None;
                let mut link_request = None;
                while let Some(Ok(Message::Text(text))) = ws.next().await {
                    let Ok(frames) = conn_ws::decode_client_message(&text) else {
                        continue;
                    };
                    for frame in frames {
                        let FromClient::Request(req) = frame else {
                            continue;
                        };
                        let mut send = Vec::new();
                        match req.tag.as_str() {
                            "orchestration.subscribeShell" => send.push(FromServer::Chunk {
                                request_id: req.id,
                                values: vec![
                                    json!({ "kind": "snapshot", "snapshot": {
                                        "schemaVersion": 1,
                                        "snapshotSequence": 1,
                                        "projects": [{
                                            "id": "p1",
                                            "title": "Demo",
                                            "workspaceRoot": "/tmp/demo",
                                            "defaultModelSelection": {"instanceId":"codex","model":"model-a"},
                                            "scripts": [],
                                            "createdAt": "2026-11-22T10:00:00Z",
                                            "updatedAt": "2026-11-22T10:00:00Z",
                                            "archivedAt": null
                                        }],
                                        "threads": [],
                                        "archivedThreads": []
                                    }}),
                                    json!({ "kind": "synchronized" }),
                                ],
                            }),
                            "subscribeServerConfig" => {
                                config_request = Some(req.id.clone());
                                send.push(FromServer::Chunk {
                                    request_id: req.id,
                                    values: vec![config.clone()],
                                });
                            }
                            "orchestration.subscribeThread" => {
                                let thread_id = req.payload["threadId"]
                                    .as_str()
                                    .unwrap_or_default()
                                    .to_owned();
                                let mut snap = thread_snapshot.clone();
                                snap["projection"]["thread"]["id"] = json!(thread_id);
                                if thread_id.starts_with("switch-") {
                                    switch_projection(&mut snap["projection"], &thread_id);
                                }
                                let mut values = vec![snap, json!({ "kind": "synchronized" })];
                                if thread_id == "t-link" {
                                    link_request = Some(req.id.clone());
                                }
                                if thread_id == "t-del" {
                                    if let Some(link_id) = link_request.clone() {
                                        send.push(FromServer::Chunk {
                                            request_id: link_id,
                                            values: vec![switched.clone()],
                                        });
                                    }
                                    values.push(deleted_item.clone());
                                    // The project turns `codex_work` back on, and nothing else.
                                    if let Some(config_id) = config_request.clone() {
                                        send.push(FromServer::Chunk {
                                            request_id: config_id,
                                            values: vec![settings_updated.clone()],
                                        });
                                    }
                                }
                                send.insert(
                                    0,
                                    FromServer::Chunk {
                                        request_id: req.id,
                                        values,
                                    },
                                );
                            }
                            TAG_ENSURE_SCRATCH | TAG_LAUNCH_THREAD | TAG_REFRESH_PROVIDERS | "orchestration.dispatchCommand" => {
                                let _ = calls_tx.send(MockRpcCall {
                                    tag: req.tag.clone(),
                                    payload: req.payload.clone(),
                                });
                                let exit = if req.tag == TAG_ENSURE_SCRATCH {
                                    Exit::success(json!({"projectId":"p1"}))
                                } else if req.tag == TAG_LAUNCH_THREAD {
                                    let mut projection = thread_snapshot["projection"].clone();
                                    projection["thread"]["id"] = req.payload["threadId"].clone();
                                    projection["thread"]["modelSelection"] = req.payload["modelSelection"].clone();
                                    Exit::success(json!({"threadId":req.payload["threadId"], "projection":projection,
                                                        "resumed":false, "sequence":42}))
                                } else if req.tag == TAG_REFRESH_PROVIDERS {
                                    Exit::success(pending_reply.clone())
                                } else if req.payload["threadId"] == "switch-busy" {
                                    Exit::fail(json!({
                                        "message": "Switch providers between turns.",
                                        "token": "synthetic-private-value"
                                    }))
                                } else {
                                    Exit::success(json!({ "ok": true }))
                                };
                                send.push(FromServer::Exit {
                                    request_id: req.id,
                                    exit,
                                });
                            }
                            _ => {}
                        }
                        for frame in send {
                            let _ = ws
                                .send(Message::Text(encode_server_frame(&frame).into()))
                                .await;
                        }
                    }
                }
            });
            Ok::<_, std::io::Error>((addr, calls_rx))
        })?;
        let listener = Arc::new(RecordingListener::default());
        let core = ConnCore::connect(
            format!("http://{addr}"),
            FfiCredential::Bearer {
                token: "test-bearer".to_owned(),
            },
            listener.clone(),
        )?;
        let cache = enable_engine(&core)?;
        Ok(PickerServer {
            core,
            listener,
            calls_rx,
            _cache: cache,
            _server: server_rt,
        })
    }

    impl PickerServer {
        fn for_draft() -> Self {
            // Keep the older peer fixture unclassified. Once a provider reports a
            // family, its unclassified models become search-only.
            let controls = json!([
                {"type":"select","id":"reasoningEffort","label":"Effort","options":[
                    {"id":"low","label":"Low","isDefault":true},{"id":"high","label":"High"}
                ]},
                {"type":"boolean","id":"fastMode","label":"Fast"}
            ]);
            let mut codex = provider_json("codex", json!({}));
            codex["models"][0]["capabilities"] = json!({"optionDescriptors":controls});
            codex["models"].as_array_mut().expect("models").push(json!({
                "slug":"nova-2","name":"Nova 2","isCustom":false,
                "capabilities":{"family":{"key":"nova","label":"Nova","version":"2"},
                                "optionDescriptors":controls}
            }));
            let mut work = provider_json("codex_work", json!({}));
            work["models"][1]["capabilities"] = json!({"optionDescriptors":controls});
            let server = picker_server_with_accounts(codex, work).expect("picker server");
            assert!(server.listener.wait_for(Duration::from_secs(5), |s| {
                s.providers_changed > 0 && s.shells.last().is_some_and(|sh| sh.synchronized)
            }));
            server
        }

        fn browse(
            &self,
            project: Option<&str>,
            selection: Option<FfiDraftModel>,
            query: &str,
        ) -> FfiModelPicker {
            futures::executor::block_on(self.core.model_picker(
                FfiModelPickerTarget::Draft {
                    project_id: project.map(str::to_owned),
                    selection,
                },
                query.into(),
                vec![],
                None,
                None,
            ))
        }

        fn save(
            &self,
            project: Option<&str>,
            selection: Option<FfiDraftModel>,
            instance: &str,
            model: &str,
            changes: &[(&str, &str)],
        ) -> Option<FfiDraftModel> {
            futures::executor::block_on(
                self.core.save_draft_model(
                    project.map(str::to_owned),
                    selection,
                    instance.into(),
                    model.into(),
                    changes
                        .iter()
                        .map(|(id, v)| (id.to_string(), v.to_string()))
                        .collect(),
                ),
            )
            .expect("save decision")
        }

        fn submit(
            &self,
            project: Option<&str>,
            selection: Option<FfiDraftModel>,
        ) -> Result<String, FfiError> {
            futures::executor::block_on(self.core.submit_composer(
                FfiComposerTarget::New {
                    project_id: project.map(str::to_owned),
                    selection,
                },
                "draft-key".into(),
                "First turn".into(),
                vec![],
            ))
        }

        fn launch(
            &mut self,
            project: Option<&str>,
            selection: Option<FfiDraftModel>,
        ) -> serde_json::Value {
            assert!(
                self.calls_rx.try_recv().is_err(),
                "browsing and saving are local"
            );
            assert_eq!(
                self.submit(project, selection).expect("launch"),
                "thread-draft-key"
            );
            if project.is_none() {
                assert_eq!(
                    self.calls_rx.try_recv().expect("scratch").tag,
                    TAG_ENSURE_SCRATCH
                );
            }
            let launch = self.calls_rx.try_recv().expect("one launch");
            assert_eq!(launch.tag, TAG_LAUNCH_THREAD);
            assert_eq!(launch.payload["projectId"], "p1");
            assert_eq!(launch.payload["commandId"], "draft-key");
            assert_eq!(launch.payload["initialMessage"]["text"], "First turn");
            assert!(self.calls_rx.try_recv().is_err(), "no follow-up patch");
            launch.payload["modelSelection"].clone()
        }
    }

    #[test]
    fn draft_picker_defaults_match_launch_and_general_waits_for_scratch() {
        for project in [None, Some("p1")] {
            let mut server = PickerServer::for_draft();
            server.open("switch-completed");
            let picker = server.browse(project, None, "");
            assert!(picker.loaded && !picker.sections.is_empty());
            assert_eq!(picker.selected_label.as_deref(), project.map(|_| "Model A"));
            assert_eq!(
                picker.editing_row.map(|r| r.model),
                project.map(|_| "model-a".to_owned())
            );
            assert_eq!(
                server.launch(project, None),
                json!({"instanceId":"codex","model":"model-a"})
            );
        }
    }

    #[test]
    fn draft_picker_pin_survives_reopen_and_effort_only_edit_on_first_turn() {
        for project in [None, Some("p1")] {
            let mut server = PickerServer::for_draft();
            let picker = server.browse(project, None, "nova-2");
            let row = picker
                .sections
                .iter()
                .flat_map(|s| &s.models)
                .next()
                .expect("search pin");
            assert_eq!(row.model, "nova-2");
            let pin = server
                .save(
                    project,
                    None,
                    &row.instance_id,
                    &row.model,
                    &[("fastMode", "true")],
                )
                .expect("pin");
            let reopened = server.browse(project, Some(pin.clone()), "");
            assert_eq!(reopened.selected_label.as_deref(), Some("Nova"));
            assert_eq!(reopened.selected_version.as_deref(), Some("2"));
            let edit = reopened.editing_row.expect("applied pin");
            assert_eq!(edit.model, "nova-2");
            assert!(
                edit.controls
                    .iter()
                    .any(|c| c.id == "fastMode" && c.current == "true")
            );
            let saved = server
                .save(
                    project,
                    Some(pin),
                    &edit.instance_id,
                    &edit.model,
                    &[("reasoningEffort", "high")],
                )
                .expect("effort");
            let selection = server.launch(project, Some(saved));
            assert_eq!(selection["instanceId"], "codex");
            assert_eq!(selection["model"], "nova-2");
            assert_eq!(
                selection["options"],
                json!([{"id":"fastMode","value":true},{"id":"reasoningEffort","value":"high"}])
            );
        }
    }

    #[test]
    fn draft_picker_scans_only_a_resolved_workspace_and_uses_the_enabled_account() {
        let mut server = PickerServer::for_draft();
        let scan = |project_id| {
            futures::executor::block_on(server.core.scan_workspace_models(
                FfiModelPickerTarget::Draft {
                    project_id,
                    selection: None,
                },
            ))
            .expect("plan scan")
        };
        assert_eq!(scan(None), None);
        assert!(server.calls_rx.try_recv().is_err());
        assert!(scan(Some("p1".into())).is_some());
        let refresh = server.calls_rx.try_recv().expect("scoped scan");
        assert_eq!(refresh.tag, TAG_REFRESH_PROVIDERS);
        assert_eq!(refresh.payload["cwd"], "/tmp/demo");
        assert_eq!(refresh.payload["instanceId"], "codex");

        // The fixture publishes a settings change enabling the work account in p1.
        server.core.open_thread("t-del".into());
        assert!(server.listener.wait_for(Duration::from_secs(5), |s| {
            s.providers_changed > 1 && s.deleted.iter().any(|id| id == "t-del")
        }));
        let choice = server
            .save(
                Some("p1"),
                None,
                "codex_work",
                "model-b",
                &[("reasoningEffort", "high")],
            )
            .expect("enabled account");
        assert_eq!(
            server.launch(Some("p1"), Some(choice)),
            json!({
                "instanceId": "codex_work", "model": "model-b",
                "options": [{"id":"reasoningEffort","value":"high"}]
            })
        );
    }

    /// A draft moved to another machine browses, saves and launches on that server's core alone:
    /// one scratch and one launch there with its own validated choice, nothing on the server the
    /// draft came from, and a closed destination refuses before anything is dispatched.
    #[test]
    fn draft_picker_launches_once_on_the_chosen_server_only() {
        let mut home = PickerServer::for_draft();
        let mut chosen = PickerServer::for_draft();
        let picker = chosen.browse(None, None, "nova-2");
        let row = picker
            .sections
            .iter()
            .flat_map(|s| &s.models)
            .next()
            .expect("destination catalog");
        let pin = chosen
            .save(
                None,
                None,
                &row.instance_id,
                &row.model,
                &[("reasoningEffort", "high")],
            )
            .expect("validated on the destination");
        let selection = chosen.launch(None, Some(pin.clone()));
        assert_eq!(selection["model"], "nova-2");
        assert_eq!(
            selection["options"],
            json!([{"id":"reasoningEffort","value":"high"}])
        );
        assert!(
            home.calls_rx.try_recv().is_err(),
            "the draft's first server gets no scratch, launch or patch"
        );

        chosen.core.disconnect();
        assert!(matches!(
            chosen.submit(None, Some(pin)),
            Err(FfiError::Closed)
        ));
        assert!(chosen.calls_rx.try_recv().is_err(), "nothing dispatched");
        assert!(
            home.calls_rx.try_recv().is_err(),
            "never launched elsewhere"
        );
    }

    #[test]
    fn draft_picker_validates_project_instance_and_rechecks_after_scratch() {
        let mut server = PickerServer::for_draft();
        assert!(
            server
                .save(Some("p1"), None, "codex_work", "model-b", &[])
                .is_none()
        );
        assert!(
            server
                .save(None, None, "codex_work", "model-a", &[])
                .is_none()
        );
        let saved = server
            .save(None, None, "codex_work", "model-b", &[])
            .expect("globally offered");
        assert!(server.calls_rx.try_recv().is_err());
        let error = server
            .submit(None, Some(saved))
            .expect_err("disabled in resolved scratch");
        assert!(
            matches!(error, FfiError::InvalidInput { message } if message.contains("unavailable"))
        );
        assert_eq!(
            server.calls_rx.try_recv().expect("resolved scratch").tag,
            TAG_ENSURE_SCRATCH
        );
        assert!(
            server.calls_rx.try_recv().is_err(),
            "never launch with a fallback"
        );
    }

    #[test]
    fn draft_picker_rejects_effort_reserved_for_prompts_in_resolved_workspace() {
        let private = "synthetic-reserved-effort";
        let mut codex = provider_json("codex", json!({}));
        codex["models"][0]["capabilities"] = json!({"optionDescriptors":[{
            "type":"select", "id":"reasoningEffort", "label":"Effort",
            "options":[{"id":"low","label":"Low"},{"id":private,"label":"Extra"}]
        }]});
        let mut local = codex["models"].clone();
        local[0]["capabilities"]["optionDescriptors"][0]["promptInjectedValues"] = json!([private]);
        codex["workspaceSnapshots"] = json!([{
            "cwd":"/tmp/demo", "checkedAt":"2026-11-24T00:00:00Z",
            "slashCommands":[], "skills":[], "models":local
        }]);
        let mut server = picker_server_with_accounts(codex, provider_json("codex_work", json!({})))
            .expect("picker server");
        assert!(server.listener.wait_for(Duration::from_secs(5), |s| {
            s.providers_changed > 0 && s.shells.last().is_some_and(|sh| sh.synchronized)
        }));
        let changes = [("reasoningEffort", private)];
        let saved = server
            .save(None, None, "codex", "model-a", &changes)
            .expect("effort is selectable in General");
        let row = server
            .browse(Some("p1"), None, "")
            .editing_row
            .expect("workspace model");
        assert_eq!(row.controls[0].values, ["low"]);
        assert!(
            server
                .save(Some("p1"), None, "codex", "model-a", &changes)
                .is_none()
        );
        assert!(server.calls_rx.try_recv().is_err());

        let error = server
            .submit(None, Some(saved))
            .expect_err("reserved in scratch");
        assert!(!format!("{error:?}").contains(private));
        assert!(
            matches!(error, FfiError::InvalidInput { message } if message.contains("unavailable"))
        );
        assert_eq!(
            server.calls_rx.try_recv().expect("resolve scratch").tag,
            TAG_ENSURE_SCRATCH
        );
        assert!(server.calls_rx.try_recv().is_err(), "no launch or patch");
    }

    #[test]
    fn draft_picker_rejects_stale_options_without_exposing_values() {
        let mut server = PickerServer::for_draft();
        let private = "synthetic-private-choice";
        assert!(
            server
                .save(
                    Some("p1"),
                    None,
                    "codex",
                    "model-a",
                    &[("reasoningEffort", private)]
                )
                .is_none()
        );
        let mut saved = server
            .save(
                Some("p1"),
                None,
                "codex",
                "model-a",
                &[("reasoningEffort", "high")],
            )
            .expect("effort-only change");
        saved.options.insert(
            "reasoningEffort".into(),
            crate::FfiModelValue::Choice {
                value: private.into(),
            },
        );
        assert!(!format!("{saved:?}").contains(private));
        let error = server
            .submit(Some("p1"), Some(saved))
            .expect_err("stale setting");
        assert!(!format!("{error:?}").contains(private));
        assert!(
            matches!(error, FfiError::InvalidInput { message } if message.contains("unavailable"))
        );
        assert!(server.calls_rx.try_recv().is_err());
    }

    /// A thread opened by link (no shell row) keeps its project's provider switches; a scan that
    /// comes back pending returns its cooldown deadline; a project-only enablement change and a
    /// `thread.deleted` reach the listener.
    #[test]
    #[expect(
        clippy::panic_in_result_fn,
        reason = "test uses assert! for diffs while propagating setup errors with ?"
    )]
    fn picker_follows_the_projection_scan_deadline_and_settings_changes()
    -> Result<(), Box<dyn std::error::Error>> {
        let PickerServer {
            core,
            listener,
            calls_rx,
            _cache,
            _server,
        } = picker_server()?;
        assert!(
            listener.wait_for(Duration::from_secs(5), |s| {
                s.providers_changed >= 1 && s.shells.last().is_some_and(|sh| sh.synchronized)
            }),
            "the provider list and shell arrive"
        );

        // Before the thread's detail arrives its scope is unknown: loading, and Save sends nothing.
        let early = futures::executor::block_on(core.model_picker(
            FfiModelPickerTarget::Thread {
                thread_id: "t-link".to_owned(),
            },
            String::new(),
            vec!["codex_work".to_owned()],
            None,
            None,
        ));
        assert!(
            !early.loaded && early.sections.is_empty(),
            "an unknown scope is loading, offering nothing from other projects"
        );
        for instance in ["codex", "codex_work"] {
            let early_save = futures::executor::block_on(core.save_thread_model(
                "t-link".to_owned(),
                instance.to_owned(),
                "model-b".to_owned(),
            ))?;
            assert_eq!(
                early_save,
                FfiModelSave::NotReady,
                "Save waits for the scope ({instance})"
            );
        }

        core.open_thread("t-link".to_owned());
        assert!(
            listener.wait_for(Duration::from_secs(5), |s| {
                s.threads.iter().any(|th| th.thread_id == "t-link")
            }),
            "the linked thread's projection arrives"
        );
        let offered = |core: &ConnCore| -> Vec<String> {
            futures::executor::block_on(core.model_picker(
                FfiModelPickerTarget::Thread {
                    thread_id: "t-link".to_owned(),
                },
                String::new(),
                vec!["codex_work".to_owned()],
                None,
                None,
            ))
            .sections
            .into_iter()
            .map(|section| section.instance_id)
            .collect()
        };
        assert_eq!(
            offered(&core),
            ["codex"],
            "the project keeps codex_work out without a shell row"
        );
        let save = futures::executor::block_on(core.save_thread_model(
            "t-link".to_owned(),
            "codex_work".to_owned(),
            "model-b".to_owned(),
        ))?;
        assert_eq!(
            save,
            FfiModelSave::Unavailable,
            "Save refuses the project-disabled model"
        );

        let recheck = futures::executor::block_on(core.scan_workspace_models(
            FfiModelPickerTarget::Thread {
                thread_id: "t-link".to_owned(),
            },
        ))?;
        assert_eq!(
            recheck,
            Some(u64::try_from(WORKSPACE_SCAN_RETRY_COOLDOWN_MS)?),
            "a scan that comes back pending returns its cooldown deadline"
        );
        let mut calls_rx = calls_rx;
        let scan = calls_rx.try_recv().expect("the scan reached the server");
        assert_eq!(
            scan.tag, "server.refreshProviders",
            "the scan asks for a refresh"
        );
        assert_eq!(
            (
                scan.payload["instanceId"].as_str(),
                scan.payload["cwd"].as_str()
            ),
            (Some("codex"), Some("/tmp/demo")),
            "for the thread's provider in its project's root"
        );
        assert!(
            calls_rx.try_recv().is_err(),
            "the refused Save sent nothing"
        );

        let before = listener
            .inner
            .lock()
            .expect("listener lock")
            .providers_changed;
        core.open_thread("t-del".to_owned());
        assert!(
            listener.wait_for(Duration::from_secs(5), |s| {
                s.providers_changed > before && s.deleted.iter().any(|id| id == "t-del")
            }),
            "a project-only settings change and a thread.deleted reach the listener"
        );
        assert_eq!(
            offered(&core),
            ["codex", "codex_work"],
            "the reloaded picker follows the project"
        );

        // `thread.model-selection-updated` moved t-link from model A to model B.
        assert!(
            listener.wait_for(Duration::from_secs(5), |s| {
                s.threads.iter().any(|th| {
                    th.thread_id == "t-link" && th.model_label.as_deref() == Some("model-b")
                })
            }),
            "the header follows the model event"
        );
        let picker = futures::executor::block_on(core.model_picker(
            FfiModelPickerTarget::Thread {
                thread_id: "t-link".to_owned(),
            },
            String::new(),
            Vec::new(),
            None,
            None,
        ));
        assert_eq!(
            picker.selected_label.as_deref(),
            Some("Model B"),
            "the chip shows model B"
        );
        let checked: Vec<_> = picker
            .sections
            .iter()
            .flat_map(|section| section.models.iter())
            .filter(|row| row.selected)
            .map(|row| row.model.as_str())
            .collect();
        assert_eq!(checked, ["model-b"], "the sheet checks model B");
        let back_to_a = futures::executor::block_on(core.save_thread_model(
            "t-link".to_owned(),
            "codex".to_owned(),
            "model-a".to_owned(),
        ))?;
        assert_eq!(
            back_to_a,
            FfiModelSave::Saved,
            "picking A again is a change, not Unchanged"
        );
        let dispatched = calls_rx.try_recv().expect("the switch reached the server");
        assert_eq!(
            dispatched.payload["modelSelection"]["model"].as_str(),
            Some("model-a"),
            "the switch back to A is sent"
        );

        Ok(())
    }

    #[test]
    fn picker_switch_sends_the_offered_instance_before_and_between_turns() {
        let mut server = picker_server().expect("picker server");
        for id in ["switch-new", "switch-completed"] {
            server.open(id);
            let picker = futures::executor::block_on(server.core.model_picker(
                FfiModelPickerTarget::Thread {
                    thread_id: id.into(),
                },
                String::new(),
                Vec::new(),
                None,
                None,
            ));
            let rows: Vec<_> = picker
                .sections
                .iter()
                .flat_map(|section| &section.models)
                .map(|row| (row.instance_id.as_str(), row.model.as_str()))
                .collect();
            assert_eq!(
                rows,
                [
                    ("codex_work", "model-b"),
                    ("ag-work", "model-a"),
                    ("ag-work", "model-b")
                ],
                "{id}"
            );
            let save = |instance: &str, model: &str| {
                futures::executor::block_on(server.core.save_thread_model(
                    id.into(),
                    instance.into(),
                    model.into(),
                ))
                .expect("save decision")
            };
            assert_eq!(
                save("codex", "model-b"),
                FfiModelSave::Unavailable,
                "project disabled"
            );
            assert_eq!(
                save("codex_work", "model-a"),
                FfiModelSave::Unavailable,
                "hidden model"
            );
            assert!(
                server.calls_rx.try_recv().is_err(),
                "ineligible picks send nothing"
            );
            assert_eq!(save("codex_work", "model-b"), FfiModelSave::Saved, "{id}");
            let call = server.calls_rx.try_recv().expect("switch reached server");
            assert_eq!(call.tag, "orchestration.dispatchCommand");
            assert_eq!(call.payload["type"], "thread.model-selection.set");
            assert_eq!(call.payload["threadId"], id);
            assert_eq!(
                call.payload["modelSelection"],
                json!({"instanceId":"codex_work","model":"model-b"})
            );
        }
    }

    #[test]
    fn picker_switch_propagates_a_busy_server_refusal_without_private_fields() {
        let server = picker_server().expect("picker server");
        // A run can start on the server after the client saw the completed turn.
        server.open("switch-busy");
        let result = futures::executor::block_on(server.core.save_thread_model(
            "switch-busy".into(),
            "codex_work".into(),
            "model-b".into(),
        ));
        assert!(
            matches!(result, Err(FfiError::Rpc { message }) if message == "Switch providers between turns.")
        );
    }

    #[test]
    fn contiguous_turn_idx_pagination_via_turns_sqlite_in_ffi() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build tokio runtime");
        let dir = tempfile::tempdir().expect("temp dir");
        let db_path = dir.path().join("threads.sqlite3");

        let turns: Vec<conn_proto::Turn> = (0..45u64)
            .map(|idx| conn_proto::Turn {
                turn_idx: idx,
                turn_id: format!("turn-{idx:03}"),
                thread_id: "ffi-turns-thread".to_owned(),
                status: if idx == 12 {
                    conn_proto::TurnStatus::Interrupted
                } else {
                    conn_proto::TurnStatus::Completed
                },
                created_at_ms: 1_700_000_000_000 + (idx as i64) * 1000,
                completed_at_ms: Some(1_700_000_000_500 + (idx as i64) * 1000),
                items: vec![
                    conn_proto::TurnItem {
                        id: format!("u-{idx:03}"),
                        turn_id: Some(format!("turn-{idx:03}")),
                        run_id: Some(format!("turn-{idx:03}")),
                        ordinal: Some((idx as i64) * 2),
                        kind: conn_proto::TurnItemKind::UserMessage,
                        status: conn_proto::TurnItemStatus::Completed,
                        text: format!("iOS user turn {idx:03}"),
                        created_at_ms: 1_700_000_000_000 + (idx as i64) * 1000,
                        updated_at_ms: 1_700_000_000_000 + (idx as i64) * 1000,
                        metadata_json: None,
                    },
                    conn_proto::TurnItem {
                        id: format!("a-{idx:03}"),
                        turn_id: Some(format!("turn-{idx:03}")),
                        run_id: Some(format!("turn-{idx:03}")),
                        ordinal: Some((idx as i64) * 2 + 1),
                        kind: conn_proto::TurnItemKind::AssistantMessage,
                        status: if idx == 12 {
                            conn_proto::TurnItemStatus::Cancelled
                        } else {
                            conn_proto::TurnItemStatus::Completed
                        },
                        text: format!("iOS assistant turn {idx:03}"),
                        created_at_ms: 1_700_000_000_100 + (idx as i64) * 1000,
                        updated_at_ms: 1_700_000_000_500 + (idx as i64) * 1000,
                        metadata_json: None,
                    },
                ],
            })
            .collect();

        rt.block_on(async {
            let config = conn_client::ServerConfig {
                http_base_url: url::Url::parse("http://127.0.0.1:9").expect("valid url"),
                credential: conn_client::Credential::Bearer("test".to_owned()),
            };
            let (connection, _events) =
                conn_client::Connection::start(config, &tokio::runtime::Handle::current());
            let mut engine = conn_cache::Engine::open(
                &db_path,
                "ios-env",
                connection,
                conn_cache::Settings::default(),
            )
            .await
            .expect("open conn_cache::Engine");

            engine
                .record_settled_turns("ffi-turns-thread", &turns, Some(false))
                .await
                .expect("seed 45 turns");
            engine.turn_cache().reset_write_count();

            let cold = engine
                .open_thread_turns_cold("ffi-turns-thread", 20)
                .await
                .expect("cold open")
                .expect("cold page");
            assert_eq!(
                cold.lowest_turn_idx,
                Some(25),
                "cold open starts at turn 25"
            );

            // Paginate upward through the exact FFI `History::Older` helper until turn_idx == 0.
            let mut steps = 0usize;
            while let Some(pending) = engine.older("ffi-turns-thread") {
                let window = pending.await.expect("older window resolves");
                assert!(
                    History::Older.finish(&mut engine, "ffi-turns-thread", window),
                    "FFI History::Older finish must report progress"
                );
                steps += 1;
                assert!(steps <= 5, "pagination must terminate cleanly");
            }
            assert_eq!(steps, 2, "45 turns => 20 cold + 20 older + 5 older");
            assert_eq!(
                engine.turn_cache_write_count(),
                0,
                "cold open + upward pagination must perform 0 writes to turns.sqlite"
            );

            let state = engine.thread("ffi-turns-thread").expect("thread held");
            assert!(!state.has_more_history, "reached turn_idx 0");
            assert_eq!(
                state.turn_idx_window().map(|w| w.loaded_indices.clone()),
                Some((0..45u64).collect()),
                "FFI thread window must contain contiguous turns 0..45"
            );
            let snapshot = crate::types::build_thread_snapshot(
                state,
                None,
                &conn_state::providers::ModelCatalog::default(),
            );
            assert_eq!(
                snapshot.entries.len(),
                90,
                "FfiThreadSnapshot must project all 45 contiguous turns (90 entries)"
            );
            assert!(!snapshot.has_earlier, "snapshot has_earlier=false");
        });
    }

    #[test]
    fn enqueue_reply_keeps_local_file_and_reuses_ready_upload_online_and_offline() {
        let server_rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap_or_else(|e| panic!("{e}"));
        let config: serde_json::Value = serde_json::from_str(include_str!(
            "../../conn-state/tests/fixtures/server-config-snapshot.json"
        ))
        .unwrap_or_else(|e| panic!("{e}"));
        let (stop_tx, stop_rx) = watch::channel(false);
        let (url, ledger, accept_task) = server_rt.block_on(
            crate::outbox::tests::fake::spawn_with(Some(config), Some(stop_rx)),
        );
        let mut wait_stop = stop_tx.subscribe();
        let server_thread = std::thread::spawn(move || {
            server_rt.block_on(async move {
                let _ = wait_stop.wait_for(|&stopped| stopped).await;
                let _ = accept_task.await;
            });
        });

        let listener = Arc::new(RecordingListener::default());
        let core = ConnCore::connect(
            url.to_string(),
            FfiCredential::Bearer {
                token: "test-bearer".to_owned(),
            },
            listener.clone(),
        )
        .unwrap_or_else(|e| panic!("{e:?}"));
        let cache = enable_engine(&core).unwrap_or_else(|e| panic!("{e}"));
        assert!(
            listener.wait_for(Duration::from_secs(5), |s| {
                s.providers_changed >= 1
                    && matches!(s.statuses.last(), Some(FfiConnectionStatus::Connected))
            }),
            "core must connect and load upload capabilities"
        );

        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let stage = |id: &str, name: &str, bytes: &[u8]| {
            let picked = dir.path().join(name);
            std::fs::write(&picked, bytes).unwrap_or_else(|e| panic!("{e}"));
            let file = FfiComposerFile {
                id: id.to_owned(),
                path: picked.display().to_string(),
                name: name.to_owned(),
                mime_type: "image/png".to_owned(),
            };
            let _ = core
                .runtime_handle
                .block_on(core.ready_uploads(std::slice::from_ref(&file)))
                .unwrap_or_else(|e| panic!("{e:?}"));
            (picked, file)
        };
        let (online_picked, online_file) = stage("f-online", "online.png", b"online-png");
        let (offline_picked, offline_file) = stage("f-offline", "offline.png", b"offline-png");
        assert_eq!(ledger.lock().unwrap_or_else(|e| e.into_inner()).uploads, 2);

        // Online: keeps a durable local copy before returning AND reuses the ready upload.
        let _ = futures::executor::block_on(core.submit_composer(
            FfiComposerTarget::Reply {
                thread_id: "thread-1".to_owned(),
                mode: FfiSendMode::Auto,
            },
            "online-key".to_owned(),
            "hello".to_owned(),
            vec![online_file],
        ))
        .unwrap_or_else(|e| panic!("{e:?}"));
        std::fs::remove_file(&online_picked).unwrap_or_else(|e| panic!("{e}"));
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline
            && ledger
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .posted
                .is_empty()
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        {
            let l = ledger.lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(l.dispatches[0].0, "online-key");
            assert_eq!(l.posted, ["hello"]);
            assert_eq!(l.sent_attachments, vec![vec!["att-ready-1"]]);
            assert_eq!(
                l.uploads, 2,
                "online send must reuse the eager upload without re-uploading"
            );
        }
        assert_eq!(
            std::fs::read(
                cache
                    .path()
                    .join("outbox-files")
                    .join("message-online-key")
                    .join("0")
            )
            .unwrap_or_default(),
            b"online-png"
        );

        // Offline: even with a ready upload, persists `OutboxFile::Local` surviving picker delete.
        let _ = stop_tx.send(true);
        let _ = server_thread.join();
        assert!(
            listener.wait_for(Duration::from_secs(5), |s| {
                matches!(
                    s.statuses.last(),
                    Some(FfiConnectionStatus::Reconnecting { .. })
                )
            }),
            "core must transition to Reconnecting once the server drops"
        );
        let _ = futures::executor::block_on(core.submit_composer(
            FfiComposerTarget::Reply {
                thread_id: "thread-1".to_owned(),
                mode: FfiSendMode::Auto,
            },
            "offline-key".to_owned(),
            "offline".to_owned(),
            vec![offline_file],
        ))
        .unwrap_or_else(|e| panic!("{e:?}"));
        std::fs::remove_file(&offline_picked).unwrap_or_else(|e| panic!("{e}"));
        let durable = core
            .durable()
            .unwrap_or_else(|| panic!("durable outbox must be open"));
        let entries = core
            .runtime_handle
            .block_on(durable.outbox.list())
            .unwrap_or_else(|e| panic!("{e}"));
        let saved = entries
            .iter()
            .find(|entry| entry.message_id == "message-offline-key")
            .unwrap_or_else(|| panic!("offline reply must be saved in outbox"));
        assert_eq!(saved.state, conn_cache::OutboxState::Pending);
        let conn_cache::OutboxFile::Local { path, .. } = &saved.files[0] else {
            panic!("offline reply must persist OutboxFile::Local");
        };
        assert_eq!(std::fs::read(path).unwrap_or_default(), b"offline-png");
        assert!(
            core.upload_status("f-offline".to_owned()).is_none(),
            "picker upload entry should be forgotten after enqueue"
        );
        assert_eq!(
            ledger.lock().unwrap_or_else(|e| e.into_inner()).posted,
            ["hello"],
            "nothing should dispatch while offline"
        );
        core.disconnect();
    }
}
