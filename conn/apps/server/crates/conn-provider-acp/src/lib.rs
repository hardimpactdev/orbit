//! The ACP provider for Conn Server: agents that speak the Agent Client Protocol on stdio
//! (Grok and Antigravity; Kiro, fx and the ACP registry would follow the same runtime).
//!
//! - [`protocol`], [`ordered`]: JSON-RPC frames, written with upstream's key order.
//! - [`connection`]: request ids and replies on one agent's stdio.
//! - [`mapper`], [`tools`], [`diff`]: agent frames → `ProviderEvent`s (pure, replay-tested).
//! - [`session`]: the `Session`: process, handshake, prompts, Stop, close.
//! - [`flavor`]: what differs per agent.
//! - [`antigravity`], [`antigravity_provider`]: Google Antigravity (`agy acp`).
//! - [`antigravity_goal`]: lets a `/goal` that waits for delegated work go idle.
//! - [`antigravity_sweep`]: reclaims what its deleted and expired threads leave on disk.
//!
//! Reference behaviour: `packages/provider-acp` and `packages/provider-grok` in the Conn
//! monorepo. See `README.md` for what is ported, what is not, and the proofs.

mod antigravity;
mod antigravity_edits;
mod antigravity_goal;
mod antigravity_outcome;
mod antigravity_provider;
mod antigravity_slot;
mod antigravity_sweep;
mod antigravity_work;
mod connection;
mod diff;
mod elicitation;
pub mod flavor;
mod grok;
mod grok_background;
mod grok_status;
#[rustfmt::skip]
mod instructions;
mod mapper;
mod mcp_recovery;
mod ordered;
mod policy;
mod prompt;
mod protocol;
mod session;
mod snapshot;
mod text_generation;
mod tools;

#[cfg(test)]
mod folder_cwd;
#[cfg(test)]
mod replay_agent;
#[cfg(test)]
mod replay_tests;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use conn_contract::{ProviderCapabilities, ProviderInstanceId, from_json, to_json};
use conn_provider::{
    BoxFuture, OpenSessionInput, OpenedSession, Provider, ProviderError, ProviderResult,
};
use conn_provider_support::agent_scope;
use conn_provider_support::ids::{Env, SystemEnv};
use conn_provider_support::process::{LaunchSpec, Process};
use serde_json::json;
use tokio::sync::mpsc;

pub use antigravity::{
    ANTIGRAVITY, AUTH_BROWSER_MARKER, AntigravitySettings, BROWSER_SUBCOMMAND, browser_main,
};
pub use antigravity_goal::{GOAL_HOOK_SUBCOMMAND, hook_main as goal_hook_main};
pub use antigravity_provider::{AntigravityConfig, AntigravityProvider};
pub use antigravity_sweep::{AntigravitySweep, remove_thread_slots, sweep_antigravity};
pub use flavor::{Flavor, GROK, Launch};
pub use session::{AcpSession, apply_thread_environment};

/// Locks a std mutex. A poisoned lock means a thread panicked while it held the lock: a bug.
pub(crate) fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().expect("conn-provider-acp lock poisoned")
}

/// One agent line may be this long; longer lines are dropped and logged.
const MAX_LINE_BYTES: usize = 64 * 1024 * 1024;
/// How long the end of input may take before the SIGKILL goes anyway (a writer stuck on a
/// full pipe must not hold the kill back).
const END_INPUT_WAIT: Duration = Duration::from_millis(200);
/// `processGroupTerminationGrace`: SIGTERM to SIGKILL on Stop.
const TERMINATE_GRACE: Duration = Duration::from_secs(1);

/// Ends an agent as upstream ends one it owns in a detached process group. Every signal goes through
/// the process supervisor while the agent is unreaped: once it is reaped, its PID and the group
/// named after it may belong to another process, and nothing is sent. After `Exited` no signal
/// is tried at all.
async fn stop_process(mut process: Process, kind: session::StopKind) {
    // The scope's close: the end of input first (upstream's ACP writer completes and ends stdin).
    if kind == session::StopKind::Kill {
        process.end_input(END_INPUT_WAIT).await;
    }
    // On Linux upstream's runtime owns the agent's descendants (`ownDescendantProcessGroups`): it
    // ends the process tree from `/proc`, descendants first, not the agent's group. The scope's
    // close is `terminatePosixProcessTree(0)`: SIGTERM down the tree and SIGKILL at once.
    #[cfg(target_os = "linux")]
    {
        let grace = match kind {
            session::StopKind::Kill => Some(Duration::ZERO),
            session::StopKind::Terminate => Some(TERMINATE_GRACE),
            session::StopKind::Exited => None,
        };
        if let Some(grace) = grace {
            process
                .while_unreaped(move |pid| {
                    conn_provider_support::process_tree::terminate_tree(pid, grace)
                })
                .await;
        }
    }
    // Elsewhere the group: SIGKILL at once, or SIGTERM and SIGKILL after the grace.
    #[cfg(all(unix, not(target_os = "linux")))]
    match kind {
        session::StopKind::Terminate => {
            use conn_provider_support::process::signal_group;
            let signalled = process
                .while_unreaped(|pid| async move {
                    signal_group(pid, rustix::process::Signal::TERM);
                })
                .await;
            if signalled && !process.wait_exit(TERMINATE_GRACE).await {
                process.kill();
            }
        }
        session::StopKind::Kill => process.kill(),
        session::StopKind::Exited => {}
    }
    #[cfg(not(unix))]
    let _ = kind;
    // The child is gone or going; reap it. After `Exited` the supervisor already has.
    process.shutdown().await;
}

/// The ACP `initialize` probe of a flavor (Grok's `discoverGrokMetadataViaAcpInitialize`): starts
/// The [`conn_provider::TextRoute`] of a CLI that takes its endpoint from the variable `base_url`.
pub(crate) fn env_route(
    managed: bool,
    environment: &conn_provider_support::instance::InstanceEnv,
    base_url: &str,
) -> conn_provider::TextRoute {
    conn_provider::TextRoute {
        own_setup: if !managed {
            Some("uses its own executable")
        } else if environment.get("PATH").is_some() {
            Some("sets its own PATH")
        } else {
            None
        },
        endpoint: environment
            .get(base_url)
            .map(str::to_owned)
            .or_else(|| {
                conn_support::login_env::var_os(base_url).and_then(|url| url.into_string().ok())
            })
            .and_then(|url| conn_provider_support::endpoint::origin(&url)),
    }
}

/// `<binary> agent stdio` in `cwd` with the probe environment, sends `initialize` as client
/// `conn-provider-probe`, and ends the agent as the runtime's scope does (SIGKILL to its
/// process group). `None` when the agent cannot start, fails or misses the timeout.
pub(crate) async fn initialize_probe(
    flavor: &Flavor,
    binary: &str,
    environment: &[(String, String)],
    cwd: &std::path::Path,
    timeout: Duration,
) -> Option<serde_json::Value> {
    initialize_probe_in(
        agent_scope::current(),
        flavor,
        binary,
        environment,
        cwd,
        timeout,
    )
    .await
}

/// [`initialize_probe`] with a given agent scope.
async fn initialize_probe_in(
    scope: agent_scope::AgentScope,
    flavor: &Flavor,
    binary: &str,
    environment: &[(String, String)],
    cwd: &std::path::Path,
    timeout: Duration,
) -> Option<serde_json::Value> {
    let launch = (flavor.launch)(binary, None, environment);
    // The spawn, and the agent scope's wait on the runtime, run off the runtime thread.
    let spawner = scope_spawner(scope, launch, cwd.display().to_string(), None);
    let spawned = agent_scope::spawn_blocking(move || spawner())
        .await
        .ok()?
        .ok()?;
    let (connection, mut incoming) =
        connection::Connection::start(spawned.writer, spawned.events, session::EVENT_CAPACITY);
    // Nothing is served during the probe; agent frames are read and dropped.
    let drain = tokio::spawn(async move { while incoming.recv().await.is_some() {} });
    let params = session::initialize_params(flavor, "conn-provider-probe", "0.0.0", false);
    let result = tokio::time::timeout(timeout, connection.call("initialize", params)).await;
    // The connection holds the writer: dropped, it lets the stop end the agent's input first,
    // as upstream's writer stream completes before the scope closes.
    drop(connection);
    (spawned.stop)(session::StopKind::Kill).await;
    drain.abort();
    match result {
        Ok(Ok(value)) => Some(value),
        _ => None,
    }
}

/// Lets a replay step release the deferred-finalize timer the adapter scheduled.
#[cfg(feature = "fixture-replay")]
pub type DeferredFinalizeGate =
    tokio::sync::mpsc::UnboundedSender<tokio::sync::oneshot::Sender<()>>;

/// One configured ACP agent instance.
#[derive(Clone, Debug)]
pub struct AcpConfig {
    pub model_manifest: conn_provider::LiveManifest,
    /// The executable: the user's setting, or the flavor's default name on `PATH`.
    pub binary: String,
    /// The instance's own environment entries, added to the inherited environment.
    pub environment: Vec<(String, String)>,
    /// The server's working folder (`process.cwd()`), where status probes run.
    pub server_cwd: PathBuf,
    /// The server's workspace (`host.paths.cwd`), where `grok inspect` looks for skills.
    pub workspace_cwd: Option<PathBuf>,
    /// `ACP_TEXT_FLUSH_INTERVAL` (50 ms): streamed text that changed after its first emission
    /// goes out this long later. Replays use `None` to hold text until its segment closes.
    pub text_flush_interval: Option<Duration>,
    /// `ACP_DEFERRED_FINALIZE_DEBOUNCE` (3 s): a turn whose background work ended finalizes
    /// this long after the last change. Replays shorten the delay.
    pub finalize_debounce: Duration,
    #[cfg(feature = "fixture-replay")]
    pub deferred_finalize_gate: Option<DeferredFinalizeGate>,
    /// The executable an agent starts for the stdio MCP bridge (`<it> acp-mcp-bridge`);
    /// `None`: this process's own executable (upstream's `resolveSelfInvocation`).
    pub self_command: Option<String>,
    /// Where `conn-files` saves attachments: paths in the prompt and image blocks.
    pub attachments_dir: Option<PathBuf>,
    /// What `/mcp` kept of each Conn MCP call, for results the agent drops.
    pub tool_results: Option<conn_provider::McpToolResults>,
}

impl Default for AcpConfig {
    fn default() -> Self {
        Self {
            model_manifest: Default::default(),
            binary: String::new(),
            environment: Vec::new(),
            server_cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")),
            workspace_cwd: None,
            text_flush_interval: Some(session::FLUSH_INTERVAL),
            finalize_debounce: session::FINALIZE_DEBOUNCE,
            #[cfg(feature = "fixture-replay")]
            deferred_finalize_gate: None,
            self_command: None,
            attachments_dir: None,
            tool_results: None,
        }
    }
}

pub use grok_status::GrokSettings;

/// The instance's settings and its last `ServerProvider` entry.
struct Status {
    settings: GrokSettings,
    entry: serde_json::Value,
}

pub struct AcpProvider {
    instance_id: ProviderInstanceId,
    flavor: &'static Flavor,
    config: AcpConfig,
    status: std::sync::Mutex<Status>,
    /// One probe at a time (`refreshSemaphore`).
    probing: tokio::sync::Mutex<()>,
}

impl std::fmt::Debug for AcpProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AcpProvider")
            .field("instance_id", &self.instance_id)
            .field("driver", &self.flavor.driver)
            .finish_non_exhaustive()
    }
}

impl AcpProvider {
    /// An enabled provider for the given binary and environment (examples and tests). Until
    /// the first [`Provider::refresh_status`] its entry is upstream's initial snapshot.
    pub fn new(
        instance_id: ProviderInstanceId,
        flavor: &'static Flavor,
        config: AcpConfig,
    ) -> Self {
        let settings = GrokSettings {
            binary_path: if config.binary.trim().is_empty() {
                flavor.driver.to_owned()
            } else {
                config.binary.trim().to_owned()
            },
            environment: config.environment.clone().into(),
            enabled: true,
            ..GrokSettings::default()
        };
        Self::with_settings(instance_id, flavor, config, settings)
    }

    /// A provider with explicit settings (the server reads them from `providerInstances`).
    pub fn with_settings(
        instance_id: ProviderInstanceId,
        flavor: &'static Flavor,
        config: AcpConfig,
        settings: GrokSettings,
    ) -> Self {
        let entry = grok_status::initial_entry(
            instance_id.as_str(),
            &settings,
            &conn_support::time::iso_from_ms(conn_support::time::now_ms()),
        );
        Self {
            instance_id,
            flavor,
            config,
            status: std::sync::Mutex::new(Status { settings, entry }),
            probing: tokio::sync::Mutex::new(()),
        }
    }

    fn settings(&self) -> GrokSettings {
        lock(&self.status).settings.clone()
    }

    /// The launch for a runtime mode (Grok: `grokLaunchRuntimeMode` of the policy), from the
    /// instance's current settings.
    pub fn launch(&self, runtime_mode: Option<&str>) -> Launch {
        let settings = self.settings();
        (self.flavor.launch)(&settings.binary_path, runtime_mode, &settings.environment)
    }

    /// `checkGrokProviderStatus` with the given settings, and the result kept as the entry.
    /// Probes and publishes the entry. With `defer`, a failed check (`error`, not signed out)
    /// over a ready, enabled entry keeps the old entry and returns `true`.
    async fn probe(&self, settings: GrokSettings, defer: bool) -> bool {
        let _one = self.probing.lock().await;
        {
            // New settings take effect at once; until the probe ends the entry is upstream's
            // initial snapshot for them.
            let mut status = lock(&self.status);
            if status.settings != settings {
                status.entry = grok_status::initial_entry(
                    self.instance_id.as_str(),
                    &settings,
                    &conn_support::time::iso_from_ms(conn_support::time::now_ms()),
                );
                status.settings = settings.clone();
            }
        }
        // The login shell's PATH reaches the probe as upstream's `process.env` does.
        let base = conn_support::login_env::child_env();
        let context = grok_status::ProbeContext {
            base_env: &base,
            server_cwd: &self.config.server_cwd,
            workspace_cwd: self.config.workspace_cwd.clone(),
        };
        let checked_at = conn_support::time::iso_from_ms(conn_support::time::now_ms());
        let entry =
            grok_status::check_status(self.instance_id.as_str(), &settings, &context, &checked_at)
                .await;
        let mut status = lock(&self.status);
        if defer
            && entry["status"] == "error"
            && entry["auth"]["status"] != "unauthenticated"
            && status.entry["enabled"] == true
            && status.entry["status"] == "ready"
        {
            return true;
        }
        status.settings = settings;
        status.entry = entry;
        false
    }
}

#[doc(hidden)]
pub mod status_testing {
    //! For `examples/grok_probe`: upstream's `checkGrokProviderStatus` inputs as ours.
    use std::path::Path;

    pub use crate::grok_status::GrokSettings;

    /// Runs the probe with an explicit base environment and folders.
    pub async fn check(
        instance_id: &str,
        settings: &GrokSettings,
        base_env: &[(String, String)],
        server_cwd: &Path,
        workspace_cwd: Option<&Path>,
        checked_at: &str,
    ) -> serde_json::Value {
        let context = crate::grok_status::ProbeContext {
            base_env,
            server_cwd,
            workspace_cwd: workspace_cwd.map(Path::to_path_buf),
        };
        crate::grok_status::check_status(instance_id, settings, &context, checked_at).await
    }
}

/// `grokLaunchRuntimeMode`: an explicit approval or sandbox policy launches in ask mode.
fn launch_runtime_mode(input: &OpenSessionInput) -> String {
    let policy = to_json(&input.runtime_policy);
    if input.runtime_policy.approval_policy.is_some()
        || input.runtime_policy.sandbox_policy.is_some()
    {
        "approval-required".into()
    } else {
        policy["runtimeMode"]
            .as_str()
            .unwrap_or("full-access")
            .to_owned()
    }
}

/// Starts the agent in its own agent scope (upstream's `AcpSessionRuntime`, `name: "acp"`), whose
/// OOM kill fails `thread`'s turn as out of memory. Blocking: the session runs it on a
/// blocking thread.
fn process_spawner(launch: Launch, cwd: String, thread: Option<String>) -> session::Spawner {
    scope_spawner(agent_scope::current(), launch, cwd, thread)
}

/// [`process_spawner`] in a given agent scope. Call the spawner through
/// [`agent_scope::spawn_blocking`].
fn scope_spawner(
    scope: agent_scope::AgentScope,
    launch: Launch,
    cwd: String,
    thread: Option<String>,
) -> session::Spawner {
    Arc::new(move || {
        let spec = LaunchSpec {
            program: PathBuf::from(&launch.program),
            args: launch.args.clone(),
            cwd: Some(cwd.clone()),
            env_remove: launch.env_remove.clone(),
            env_set: launch.env.clone(),
        };
        let target = agent_scope::ScopeTarget {
            name: "acp",
            thread_id: thread.clone(),
            ..Default::default()
        };
        let launch = scope.wrap_spec_blocking(spec, target);
        let (events_tx, events) = mpsc::channel(session::EVENT_CAPACITY);
        let process = Process::spawn_scoped(&launch, MAX_LINE_BYTES, events_tx, None)?;
        let writer = process.writer();
        Ok(session::Spawned {
            profile_mcp_log: None,
            writer,
            events,
            stop: Box::new(move |kind| Box::pin(stop_process(process, kind))),
        })
    })
}

impl Provider for AcpProvider {
    fn instance_id(&self) -> &ProviderInstanceId {
        &self.instance_id
    }

    fn driver(&self) -> &str {
        self.flavor.driver
    }

    fn capabilities(&self) -> BoxFuture<'_, ProviderResult<ProviderCapabilities>> {
        Box::pin(async move {
            from_json((self.flavor.capabilities)()).map_err(|e| ProviderError::Protocol {
                detail: e.to_string(),
            })
        })
    }

    fn context_window(&self, model: &str) -> Option<u64> {
        let hub = self
            .config
            .model_manifest
            .model(self.flavor.driver, model)?;
        hub.context_window
    }

    fn server_provider_entry(&self, _checked_at: &str) -> Option<serde_json::Value> {
        let entry = lock(&self.status).entry.clone();
        Some(self.config.model_manifest.classify(entry))
    }

    fn refresh_status(&self, instance: Option<serde_json::Value>) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let settings = GrokSettings::from_instance(instance.as_ref());
            self.probe(settings, false).await;
        })
    }

    fn refresh_status_on_interval(
        &self,
        instance: Option<serde_json::Value>,
        defer: bool,
    ) -> BoxFuture<'_, bool> {
        Box::pin(async move {
            let settings = GrokSettings::from_instance(instance.as_ref());
            {
                let status = lock(&self.status);
                if status.settings == settings
                    && (!settings.enabled || status.entry["status"] == "ready")
                {
                    return false;
                }
            }
            self.probe(settings, defer).await
        })
    }

    fn generate_text(
        &self,
        request: conn_provider::TextGenerationRequest,
    ) -> BoxFuture<'_, ProviderResult<serde_json::Value>> {
        Box::pin(async move {
            if !self.settings().enabled || request.investigate {
                return Err(ProviderError::Unsupported {
                    operation: "generate_text",
                });
            }
            let cwd = request.cwd.clone();
            text_generation::Helper {
                spawner: process_spawner(self.launch(Some("approval-required")), cwd.clone(), None),
                cwd,
                antigravity: None,
            }
            .generate(request)
            .await
        })
    }

    fn text_route(&self) -> BoxFuture<'_, conn_provider::TextRoute> {
        let settings = self.settings();
        let route = env_route(
            settings.binary_path == "grok",
            &settings.environment,
            "GROK_MODELS_BASE_URL",
        );
        Box::pin(async move { route })
    }

    fn open_session(
        &self,
        input: OpenSessionInput,
    ) -> BoxFuture<'_, ProviderResult<OpenedSession>> {
        Box::pin(async move {
            if !lock(&self.status).settings.enabled {
                // Upstream refuses a turn on a disabled instance before any adapter call.
                return Err(ProviderError::Failed {
                    operation: "open_session",
                    detail: "This provider is disabled.".into(),
                });
            }
            let cwd = input.runtime_policy.cwd.clone().unwrap_or_else(|| {
                std::env::current_dir()
                    .map(|d| d.display().to_string())
                    .unwrap_or_default()
            });
            let runtime_mode = launch_runtime_mode(&input);
            let mut launch = self.launch(Some(&runtime_mode));
            let policy = to_json(&input.runtime_policy);
            let config = session::Config {
                flush_interval: self.config.text_flush_interval,
                finalize_debounce: self.config.finalize_debounce,
                #[cfg(feature = "fixture-replay")]
                deferred_finalize_gate: self.config.deferred_finalize_gate.clone(),
                flavor: self.flavor,
                instance_id: self.instance_id.as_str().to_owned(),
                provider_session_id: input.provider_session_id.as_str().to_owned(),
                cwd: cwd.clone(),
                policy: policy.clone(),
                runtime_mode: policy["runtimeMode"]
                    .as_str()
                    .unwrap_or("full-access")
                    .to_owned(),
                effort: crate::grok::selection_effort(&to_json(&input.model_selection)),
                model: crate::grok::named_model(&to_json(&input.model_selection)),
                mcp_servers: input.mcp_servers.clone(),
                client_version: "0.0.0".into(),
                attachments_dir: self.config.attachments_dir.clone(),
                auth_method: None,
                profile: None,
                app_data: None,
                skill_cli: Some((launch.program.clone(), {
                    let mut env = conn_support::login_env::child_env();
                    for (k, v) in &launch.env {
                        env.retain(|(name, _)| name != k);
                        env.push((k.clone(), v.clone()));
                    }
                    env
                })),
                observer: None,
                tool_results: self.config.tool_results.clone(),
                lazy_session_new: false,
                self_command: self.config.self_command.clone().unwrap_or_else(|| {
                    std::env::current_exe()
                        .map(|p| p.display().to_string())
                        .unwrap_or_default()
                }),
            };
            session::apply_thread_environment(
                &mut launch.env,
                input.thread_id.as_str(),
                &config.mcp_servers,
                &config.self_command,
            );
            let (tx, events) = mpsc::channel(session::EVENT_CAPACITY);
            let (session, _) = AcpSession::open(
                config,
                process_spawner(launch, cwd.clone(), Some(input.thread_id.to_string())),
                session::system_env(),
                tx,
            )
            .await?;
            let now = SystemEnv.now();
            session.bind_thread(input.thread_id.as_str()).await;
            let row = json!({
                "id": input.provider_session_id.as_str(),
                "driver": self.flavor.driver,
                "providerInstanceId": self.instance_id.as_str(),
                "status": "ready",
                "cwd": cwd,
                "model": to_json(&input.model_selection)["model"],
                "capabilities": session.negotiated_capabilities((self.flavor.capabilities)()).await,
                "createdAt": now,
                "updatedAt": now,
                "lastError": null,
            });
            let provider_session = from_json(row).map_err(|e| ProviderError::Protocol {
                detail: e.to_string(),
            })?;
            Ok(OpenedSession {
                session: Box::new(session),
                events,
                provider_session,
                background_tasks_end_with_process: false,
            })
        })
    }
}

/// Convert recorded calls to trait inputs for replay tests and memory measurements.
#[doc(hidden)]
pub mod testing {
    use conn_contract::from_json;
    use conn_provider::{TurnInput, TurnMessage};
    use serde_json::Value;

    fn field<T: serde::de::DeserializeOwned>(v: &Value) -> T {
        // Test inputs come from upstream's own calls; a mismatch is a broken capture.
        from_json(v.clone()).expect("an upstream call input field")
    }

    /// The TS `startTurn` input as the trait's `TurnInput`.
    pub fn turn_input(v: &Value) -> TurnInput {
        let message = &v["message"];
        TurnInput {
            context_window: None,
            native_thread_has_turns: v["nativeThreadHasTurns"].as_bool(),
            restart_continuation_of_run_id: None,
            app_context: v["appContext"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|e| {
                    Some(conn_provider::AppContextEntry {
                        key: e["key"].as_str()?.into(),
                        text: e["text"].as_str()?.into(),
                    })
                })
                .collect(),
            app_thread: field(&v["appThread"]),
            thread_id: field(&v["threadId"]),
            run_id: field(&v["runId"]),
            run_ordinal: v["runOrdinal"]
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .unwrap_or(1),
            provider_turn_ordinal: v["providerTurnOrdinal"]
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .unwrap_or(1),
            attempt_id: field(&v["attemptId"]),
            root_node_id: field(&v["rootNodeId"]),
            provider_thread: field(&v["providerThread"]),
            message: TurnMessage {
                message_id: field(&message["messageId"]),
                text: message["text"].as_str().unwrap_or("").to_owned(),
                attachments: message.get("attachments").map(field).unwrap_or_default(),
                created_by: field(&message["createdBy"]),
                creation_source: field(&message["creationSource"]),
                scheduled_task_id: None,
                sender_thread_id: None,
                injected: Default::default(),
            },
            model_selection: field(&v["modelSelection"]),
            runtime_policy: field(&v["runtimePolicy"]),
        }
    }
}

#[cfg(test)]
mod route_tests {
    use conn_provider_support::instance::InstanceEnv;

    #[test]
    fn a_route_names_its_endpoint_and_any_setup_of_its_own() {
        let route = |managed, env: &[(&str, &str)]| {
            let env = env.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned()));
            super::env_route(managed, &env.collect::<InstanceEnv>(), "CONN_TEST_BASE_URL")
        };
        let base = ("CONN_TEST_BASE_URL", "HTTP://Router.test:80/v1");
        let managed = route(true, &[base]);
        assert_eq!(managed.endpoint.as_deref(), Some("http://router.test"));
        assert_eq!(managed.own_setup, None);
        assert!(route(false, &[base]).own_setup.is_some());
        assert!(route(true, &[base, ("PATH", "/own")]).own_setup.is_some());
        assert_eq!(route(true, &[]).endpoint, None);
    }
}

#[cfg(test)]
mod agent_scope_tests {
    use std::sync::Arc;
    use std::time::Duration;

    use conn_provider_support::agent_scope::{AgentScope, RealHost};

    /// The Grok status probe starts its agent from a task. With a live agent scope (any Linux
    /// host, even one without a user manager) the scope's wait on the runtime must run off the
    /// runtime thread; inline, Tokio panics, and a release server aborts at boot.
    #[tokio::test(flavor = "current_thread")]
    async fn the_grok_probe_spawns_off_the_runtime_thread_with_a_live_scope() {
        let scope =
            AgentScope::start_on(Arc::new(RealHost), "/state", None, std::env::var_os("PATH"))
                .await;
        let cwd = std::env::temp_dir();
        let answer = super::initialize_probe_in(
            scope,
            &crate::flavor::GROK,
            "/bin/cat",
            &[],
            &cwd,
            Duration::from_secs(2),
        )
        .await;
        assert_eq!(answer, None, "`cat` is no ACP agent");
    }
}
