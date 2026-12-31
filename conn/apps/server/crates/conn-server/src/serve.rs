//! Builds and runs the whole server: engine, providers, auth, router. `main.rs` parses the
//! command line (`cli.rs`); test binaries call [`serve`] with their own providers.

use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use conn_engine::{Engine, EngineConfig, ProjectConfig, SqliteEngine};
use conn_provider::Provider;

use crate::{
    AppState,
    cli::{self, Command, ServeArgs},
    environment::Environment,
    home::{self, OwnershipError, RuntimeState},
    host::{EngineHooks, Host},
    method_table,
    methods::{Deps, vcs::VcsShared},
    router,
};

/// Grok's `providerInstances.grok` settings as the settings store reads `<state_dir>/settings.json`
/// (legacy provider map included), so a Grok task due at start does not meet a
/// disabled instance before the first status refresh. Reads the file with `std::fs`: call it
/// before the runtime starts. A file that does not decode gives Grok's default (off); the
/// settings store logs it.
pub fn stored_grok_settings(state_dir: &std::path::Path) -> conn_provider_acp::GrokSettings {
    let stored = crate::settings::effective(&state_dir.join("settings.json"));
    conn_provider_acp::GrokSettings::from_instance(
        stored.get("providerInstances").and_then(|p| p.get("grok")),
    )
}

#[derive(Debug)]
pub struct ServeOptions {
    pub listen: SocketAddr,
    pub state_dir: PathBuf,
    /// Canonical folders offered as projects: the served folder in the bare form.
    pub projects: Vec<PathBuf>,
    pub label: Option<String>,
    pub cwd: PathBuf,
    /// The provider-specific default, an explicit idle timeout, or disabled idle cleanup.
    pub session_idle: conn_engine::IdleTimeout,
    /// `--sdk-host`. Read by `main` when it builds the Claude provider.
    pub sdk_host: Option<PathBuf>,
    /// `--scratch-dir`: the No project's folder. `None`: `<state-dir>/scratch`.
    pub scratch_dir: Option<PathBuf>,
    /// The live model manifest shared with every provider built by `main`.
    pub model_manifest: conn_provider::LiveManifest,
    /// Providers report entry changes here; the config streams listen.
    pub status_notifier: conn_provider::StatusNotifier,
    /// Conn MCP tool results `/mcp` records for ACP agents that drop them; `main` gives the
    /// same store to the ACP providers.
    pub mcp_tool_results: conn_provider::McpToolResults,
    /// Pre-claimed systemd socket-activated TCP listener (`LISTEN_FDS`), adopted before any
    /// startup subprocess (`login_env`, `AgentScope`, providers) spawns so raw fd 3 is closed
    /// and the active fd carries `FD_CLOEXEC`.
    pub activated_listener: Option<std::net::TcpListener>,
}

impl ServeOptions {
    /// Reads the `serve` command line or runs another command and exits.
    pub fn from_args() -> Self {
        Self::from_args_with(|| {})
    }

    /// Calls `on_serve` once the command is known to be `serve`.
    pub fn from_args_with(on_serve: impl FnOnce()) -> Self {
        match cli::parse(std::env::args().skip(1).collect()) {
            Ok(Command::Serve(args)) => {
                on_serve();
                Self::from_serve_args(args)
            }
            Ok(other) => std::process::exit(cli::run(other)),
            Err(message) => {
                eprintln!("{message}\n\n{}", cli::USAGE);
                std::process::exit(2);
            }
        }
    }

    pub fn from_serve_args(args: ServeArgs) -> Self {
        // Adopt systemd socket activation (if any) before `login_env::hydrate()` or any provider
        // spawns a subprocess, ensuring original raw fd 3 is closed and the adopted fd has
        // `FD_CLOEXEC`. Fail fast if systemd handed us `LISTEN_FDS` that cannot be adopted.
        let activated_listener = or_exit(
            crate::systemd_socket::take_tcp_listener(),
            "cannot adopt systemd socket activation fd",
        );
        Self {
            listen: args.listen,
            state_dir: args.state_dir,
            projects: args.projects,
            label: args.label,
            cwd: args.cwd,
            session_idle: args.session_idle,
            sdk_host: args.sdk_host,
            scratch_dir: args.scratch_dir,
            model_manifest: Default::default(),
            status_notifier: conn_provider::StatusNotifier::default(),
            mcp_tool_results: conn_provider::McpToolResults::default(),
            activated_listener,
        }
    }
}

pub use crate::environment::inert;

/// The caller reads the login environment first (`conn_support::login_env::hydrate`), before
/// it detects `providers`.
///
/// Runs until SIGTERM or SIGINT, then stops cleanly: no new connections, open sockets close,
/// and the runtime drops every task, which kills provider children (`kill_on_drop`).
pub async fn serve(options: ServeOptions, providers: Vec<Arc<dyn Provider>>) {
    serve_with_instances(options, providers, None).await;
}

/// [`serve`] with Claude and Codex instances built from `providerInstances`: at start from the
/// stored settings (as Orbit writes them before the first boot), and again on every change.
/// `providers` are the fixed ones (Grok), listed after them.
pub async fn serve_with_instances(
    options: ServeOptions,
    providers: Vec<Arc<dyn Provider>>,
    instances: Option<Arc<crate::instances::Instances>>,
) {
    let ServeOptions {
        listen,
        state_dir,
        projects,
        label,
        cwd,
        session_idle,
        sdk_host: _,
        scratch_dir,
        model_manifest,
        status_notifier,
        mcp_tool_results,
        mut activated_listener,
    } = options;
    // Also adopt systemd socket activation here if `serve_with_instances` was invoked without
    // going through `ServeOptions::from_serve_args`, before `AgentScope` or providers spawn.
    if activated_listener.is_none() {
        activated_listener = or_exit(
            crate::systemd_socket::take_tcp_listener(),
            "cannot adopt systemd socket activation fd",
        );
    }
    // SIGHUP asks for a reload (`reload.rs`). Its default action stops the process, so the
    // handler goes in before any startup work an Orbit finalize could overlap.
    let hangup = or_exit(crate::reload::hangup(), "cannot handle SIGHUP");
    let inert = inert();
    let (providers, instances) = if inert {
        eprintln!(
            "conn-server: inert (CONN_SERVER_INERT=1): no providers, no timers, no agent runs"
        );
        (Vec::new(), None)
    } else {
        (providers, instances)
    };
    let _ownership = match home::acquire_ownership(&state_dir) {
        Ok(lock) => lock,
        Err(OwnershipError::Owned) => {
            eprintln!(
                "conn-server: another server is running on {}",
                state_dir.display()
            );
            std::process::exit(home::EXIT_STATE_DIR_OWNED);
        }
        Err(OwnershipError::Io(error)) => {
            eprintln!("conn-server: cannot use {}: {error}", state_dir.display());
            std::process::exit(1);
        }
    };
    // Before the providers start: families and Hub models resolve from the first request.
    if !crate::model_manifest::restore(&state_dir, model_manifest.clone()).await {
        eprintln!(
            "conn-server: could not load {}; models follow the provider CLIs until the Hub delivers its catalog",
            crate::model_manifest::FILE_NAME
        );
    }
    // Agent scopes (upstream's `AgentScope`): on Linux with a systemd user manager, every provider
    // CLI runs in its own scope under a memory-limited slice, so an agent's OOM kill stops
    // the agent, not this server. Before recovery: agents a killed server left in this state
    // folder's slice stop first. An inert copy starts no agents and stops none.
    if !inert {
        conn_provider_support::agent_scope::install(
            conn_provider_support::agent_scope::AgentScope::start(&state_dir).await,
        );
    }
    let mut projects: Vec<ProjectConfig> = projects
        .iter()
        .map(|root| ProjectConfig {
            title: root
                .file_name()
                .map_or_else(|| "project".into(), |n| n.to_string_lossy().into_owned()),
            workspace_root: root.to_string_lossy().into_owned(),
        })
        .collect();
    let restart = crate::restart::Restart::detect().await;
    // Boot `app.sqlite` before `Environment::load_with_app` so `AuthStore` shares the same
    // `AppHandle` and registers itself into the Laravel container.
    let laravel_app = or_exit(
        crate::laravel_app::boot(&state_dir).await,
        "cannot boot the Laravel application",
    );
    let load_environment = {
        let state_dir = state_dir.clone();
        let laravel_app = laravel_app.clone();
        tokio::task::spawn_blocking(move || {
            Environment::load_with_app(&state_dir, label, cwd, restart, laravel_app)
        })
    };
    let environment = or_exit(
        or_exit(
            load_environment.await,
            "cannot start the environment loader",
        ),
        "cannot load the state directory",
    );
    let mut environment = environment;
    if let Some(dir) = &scratch_dir {
        environment.scratch_dir.clone_from(dir);
    }
    let environment = Arc::new(environment);
    let mut linked_roots = Vec::new();
    // An inert copy keeps the projects it was copied with.
    if !inert {
        let descriptor = environment.descriptor();
        let workspace = tokio::task::spawn_blocking(move || {
            let folders = &crate::project::INSTANCE_WORKSPACES;
            let project = crate::project::instance_workspace(&descriptor, folders)?;
            let links = crate::project::linked_workspaces(&project.workspace_root, folders);
            Some((project, links))
        });
        if let Some((project, links)) = workspace.await.ok().flatten() {
            projects.push(project);
            linked_roots = links;
        }
    }
    // The label and Orbit Instance facts follow the file, the hostname and SIGHUP.
    crate::reload::start(environment.clone(), hangup);
    let restart = environment.restart.clone();
    let auth = environment.auth.clone();
    let providers = conn_provider::ProviderSet::from(providers);
    if let Some(instances) = &instances {
        instances
            .reconcile(&providers, &environment.settings.raw())
            .await;
    }
    let provider_names = providers
        .snapshot()
        .iter()
        .map(|p| p.instance_id().as_str().to_owned())
        .collect::<Vec<_>>()
        .join(", ");
    let files = Some(Arc::new(or_exit(
        conn_files::Files::open(&state_dir),
        "cannot open the files store",
    )));
    let vcs = VcsShared::default();
    let terminals = crate::methods::terminal::manager(Some(&environment));
    // One port scanner for the `localServers` methods and the idle session reaper, so the
    // reaper reuses its socket and owner caches.
    let provider_status = crate::methods::provider::ProviderStatus::with_notifier(status_notifier);
    let local_servers = crate::methods::local_servers::scanner(
        Some(terminals.clone()),
        provider_status.clone(),
        Some(environment.clone()),
    );
    let host = Arc::new(
        Host::new(
            environment.clone(),
            files.clone(),
            vcs.clone(),
            terminals.clone(),
        )
        .with_local_servers(local_servers.clone()),
    );

    // Bound (or adopted from systemd socket activation) before the engine opens: every `/mcp`
    // credential carries this address. Clients wait in the backlog until the router serves, below.
    let listener = match activated_listener {
        Some(std_listener) => match tokio::net::TcpListener::from_std(std_listener) {
            Ok(listener) => listener,
            Err(error) => {
                eprintln!("conn-server: cannot register systemd socket listener: {error}");
                std::process::exit(1);
            }
        },
        None => match tokio::net::TcpListener::bind(listen).await {
            Ok(listener) => listener,
            Err(error) => {
                eprintln!("conn-server: cannot listen on {listen}: {error}");
                std::process::exit(1);
            }
        },
    };
    let addr = or_exit(listener.local_addr(), "cannot read the listening address");
    // Bound here too, before the engine recovers any run: a server that cannot serve QUIC does not
    // start, and `/health` and the descriptor never answer for one without the QUIC it promises.
    let quic_binding = (!inert && crate::quic::enabled()).then(|| {
        or_exit(
            crate::quic::QuicSettings::from_env()
                .and_then(|settings| crate::quic::QuicBinding::bind(&state_dir, addr, settings)),
            "cannot start QUIC",
        )
    });
    let mut config = EngineConfig::new(state_dir.join("engine.sqlite"));
    config.projects = projects;
    config.linked_roots.clone_from(&linked_roots);
    config.scratch = scratch_dir;
    config.provider_set = Some(providers.clone());
    config.idle_session = session_idle;
    config.host = Some(host.clone());
    config.turn_observer = Some(host.clone());
    config.checkpoints = !inert;
    config.recover_runs = !inert;
    config.restart_policy = crate::settings::restart_policy(&environment.settings.raw());
    // The host's services (scheduled tasks, devices, `/mcp`) start below; a replayed effect
    // must find them, so the worker starts after them.
    config.hold_effects = true;
    config.inherited_credentials =
        crate::orbit_link::inherited_credentials(|name| std::env::var(name).ok());
    let text_generators = Arc::new(crate::text_generation::TextGenerators::for_settings(
        environment.settings.clone(),
    ));
    config.title_generator = Some(Arc::new(
        crate::text_generation::title::Titles::new(text_generators.clone())
            .with_providers(providers.clone(), Some(state_dir.join("attachments"))),
    ));
    // Opening reads, migrates and recovers the store: on the blocking pool, not this thread.
    let sqlite_engine = Arc::new(or_exit(
        SqliteEngine::start(config).await,
        "cannot open the engine",
    ));
    let engine: Arc<dyn Engine> = sqlite_engine.clone();
    or_exit(
        crate::project::move_saved_rows(&laravel_app, engine.as_ref(), &linked_roots).await,
        "cannot move the checkout's project",
    );
    let features = or_exit(
        feature_services(
            &state_dir,
            &laravel_app,
            &environment,
            &engine,
            inert,
            mcp_tool_results,
        )
        .await,
        "cannot start feature services",
    );
    // Peer links reach every environment the Orbit Hub lists for this Node.
    let orbit = if inert {
        None
    } else {
        match crate::orbit_link::OrbitAccess::for_server() {
            Ok(orbit) => Some(orbit),
            Err(error) => {
                eprintln!("conn-server: peer links reach no Orbit environment: {error}");
                None
            }
        }
    };
    // Thread filings live in the Orbit Hub. An inert copy must not file as the original.
    let thread_filings: Option<Arc<dyn conn_mcp::ThreadFilings>> = if inert {
        None
    } else {
        let registered = crate::thread_filings::registered_by(environment.auth.clone());
        Some(Arc::new(crate::thread_filings::HubFilings::for_server(
            registered,
        )))
    };
    let shutdown = crate::session::Shutdown::new();
    let mut deps = Deps {
        features,
        engine: Some(engine.clone()),
        providers,
        instances,
        environment: Some(environment.clone()),
        files,
        vcs,
        terminals: Some(terminals.clone()),
        workspace_locks: sqlite_engine.workspace_locks(),
        text_generators: Some(text_generators),
        oauth: Some(Arc::new(crate::oauth::McpOAuth::new(
            &state_dir.join("secrets"),
        ))),
        // An inert copy must not reach other environments as the original.
        peers: (!inert).then(|| {
            crate::peers::PeerLinks::with_orbit(environment.clone(), engine.clone(), orbit)
        }),
        thread_filings,
        provider_status,
        model_manifest,
        local_servers: Some(local_servers),
        laravel_app: Some(laravel_app.clone()),
        shutdown: Some(shutdown.clone()),
        ..Deps::default()
    };
    deps.mcp = crate::routes::mcp::service(&deps, addr);
    #[cfg(unix)]
    let mcp_uds_path = (deps.mcp.is_some() && crate::acp_mcp_bridge::uds_enabled())
        .then(|| crate::acp_mcp_bridge::mcp_uds_socket_path(&state_dir));
    #[cfg(unix)]
    if let Some(path) = &mcp_uds_path {
        deps.mcp_uds_path = Some(Arc::from(path.to_string_lossy().as_ref()));
    }
    // An inert rehearsal copy compacts and removes nothing: its threads belong to the original.
    let idle_compaction = (!inert).then(|| {
        crate::idle_compaction::IdleCompaction::new(sqlite_engine.clone(), environment.clone())
    });
    let worktree_cleanup = (!inert).then(|| {
        crate::worktree_cleanup::WorktreeCleanup::new(
            sqlite_engine.clone(),
            environment.clone(),
            terminals.clone(),
            crate::methods::pull_requests::merge_lookup(&deps),
        )
    });
    start_effects(
        &host,
        &sqlite_engine,
        EngineHooks {
            mcp: deps.mcp.clone(),
            features: deps.features.clone(),
            idle_compaction,
            worktree_cleanup: worktree_cleanup.clone(),
        },
    );
    if !inert && let Some(mcp) = &deps.mcp {
        or_exit(
            mcp.restore_orbit_settlements().await,
            "restore Orbit settlements",
        );
    }
    // After the MCP service, which settled threads' cleanup uses: the first sweep may settle.
    // An inert rehearsal copy settles nothing.
    let settlement = (!inert).then(|| {
        crate::settlement::start(
            sqlite_engine.clone(),
            environment.clone(),
            host.settlement_wake.clone(),
        )
    });
    let turn_hub = if !inert && conn_engine::turn_store_enabled() {
        let turns_db_path = state_dir.join("turns-v3.sqlite");
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
        match tokio::task::spawn_blocking(
            move || -> Result<(Arc<conn_engine::TurnStore>, usize), String> {
                let store = Arc::new(conn_engine::TurnStore::open(&turns_db_path)?);
                let recovered = store.recover_active_drafts(now_ms)?;
                Ok((store, recovered.len()))
            },
        )
        .await
        {
            Ok(Ok((store, recovered_count))) => {
                if recovered_count > 0 {
                    eprintln!(
                        "conn-server: recovered {recovered_count} mid-turn draft(s) from turns-v3.sqlite"
                    );
                }
                let hub = Arc::new(conn_engine::ThreadActorHub::new(store));
                sqlite_engine.attach_turn_hub(hub.clone());
                deps.turn_hub = Some(hub.clone());
                Some(hub)
            }
            Ok(Err(error)) => {
                eprintln!(
                    "conn-server: turns-v3.sqlite unavailable (continuing on v2 store): {error}"
                );
                None
            }
            Err(error) => {
                eprintln!("conn-server: turns-v3.sqlite init join error: {error}");
                None
            }
        }
    } else {
        None
    };
    // The scheduled sweep, 30 s after start and then every 6 hours: `engine.sqlite`'s
    // superseded events, expired threads, old receipts and the space they leave, then the turn
    // store's retention, then the files Antigravity keeps for expired and deleted threads. An
    // inert rehearsal copy sweeps nothing.
    let retention_sweep = conn_engine::configured_retention_days()
        .filter(|_| !inert)
        .map(|days| {
            spawn_retention_sweep(
                sqlite_engine.clone(),
                turn_hub.clone(),
                state_dir.clone(),
                days,
            )
        });
    let table = Arc::new(method_table(&deps));
    let quic_listener = quic_binding.map(|binding| {
        crate::quic::QuicListener::start_with_turn_hub(
            binding,
            table.clone(),
            auth.clone(),
            Some(engine.clone()),
            turn_hub.clone(),
            environment.environment_id().to_owned(),
            Some(shutdown.clone()),
        )
    });
    deps.quic = quic_listener
        .as_ref()
        .map(crate::quic::QuicListener::endpoint_info);
    let state = AppState {
        table,
        auth: auth.clone(),
        descriptor: environment.subscribe_descriptor(),
        engine: Some(engine.clone()),
        deps,
    };
    crate::laravel_app::attach_state(&laravel_app, state.clone());

    let runtime = RuntimeState::new(&addr.ip().to_string(), addr.port(), conn_support::uuid_v4());
    // The write and its fsync run on a blocking thread, as all file work here does.
    let published = {
        let (runtime, state_dir) = (runtime.clone(), state_dir.clone());
        tokio::task::spawn_blocking(move || runtime.publish(&state_dir)).await
    };
    match published {
        Ok(Ok(())) => {}
        Ok(Err(error)) => eprintln!("conn-server: could not write server-runtime.json: {error}"),
        Err(error) => eprintln!("conn-server: could not write server-runtime.json: {error}"),
    }
    println!("conn-server listening on http://{addr}");
    println!(
        "environment: {} ({})",
        environment.environment_id(),
        state_dir.display()
    );
    println!("methods: {}", state.table.coverage());
    println!("providers: {provider_names}");
    // Probes spawn provider CLIs; upstream starts them once the server is ready, too.
    // An inert copy starts none of these: each can start a turn or act on another host.
    if !inert {
        crate::methods::provider::start_status_refresh(&state.deps);
        // Tasks in linked environments: their followers, again after a restart.
        if let Some(mcp) = &state.deps.mcp {
            mcp.start_remote_tasks();
        }
        // Pull request watches: a sweep every two minutes, as upstream's `PullRequestWatchReactor`.
        crate::methods::pull_requests::start_watches(&state.deps);
    }
    // Worktree cleanup: at start, hourly, and on rule changes and deletions, as upstream's
    // `StorageCleanup`.
    let worktree_cleanup = worktree_cleanup.map(|cleanup| cleanup.start());
    // The server issues no pairing code at start and prints no pairing URL. Orbit (the Hub)
    // authorizes connections; `conn-server pair` issues a device code on request.

    let mcp = state.deps.mcp.clone();
    let mut stop_rx = shutdown.watch();
    #[cfg(unix)]
    let mcp_uds = mcp_uds_path.and_then(|path| {
        crate::routes::mcp::start_uds_server(state.clone(), path, stop_rx.clone())
    });
    let app = router(state).into_make_service_with_connect_info::<SocketAddr>();
    let listener = axum::serve::ListenerExt::tap_io(listener, |stream| {
        let _ = stream.set_nodelay(true);
        crate::session::keep_alive(stream);
    });
    let server = axum::serve(listener, app).with_graceful_shutdown(async move {
        let _ = stop_rx.wait_for(|stop| *stop).await;
    });
    let mut server = std::pin::pin!(server.into_future());
    tokio::select! {
        result = &mut server => {
            if let Err(error) = result {
                eprintln!("conn-server: {error}");
            }
        }
        signal = async {
            tokio::select! {signal=shutdown_signal()=>signal, ()=restart.wait()=>"restart requested"}
        } => {
            eprintln!("conn-server: {signal}, stopping");
            // Mark shutdown before draining: provider exits must leave runs for restart recovery.
            engine.begin_shutdown();
            if let Some(mcp) = &mcp {
                mcp.begin_stopping_remote_tasks();
            }
            // Stop accepting new HTTP requests and broadcast Close `1012 Service Restart` to all
            // open WebSockets and QUIC sessions, then wait (tightly bounded) for HTTP and the close
            // frames to flush.
            shutdown.trigger();
            let _ = tokio::time::timeout(Duration::from_secs(1), async {
                let _ = tokio::join!(&mut server, shutdown.wait_drained());
            })
            .await;
        }
    }
    stop_in_order(StopParts {
        quic_listener,
        settlement,
        retention_sweep,
        worktree_cleanup,
        host: &host,
        terminals: &terminals,
        mcp: mcp.as_deref(),
        engine: engine.as_ref(),
        turn_hub: turn_hub.as_deref(),
        laravel_app: &laravel_app,
    })
    .await;
    #[cfg(unix)]
    if let Some(handle) = mcp_uds {
        handle.abort();
    }
    let _ = tokio::task::spawn_blocking(move || runtime.clear(&state_dir)).await;
    if restart.requested() {
        // A failure exit also restarts units with Restart=on-failure.
        std::process::exit(1);
    }
}

/// The scheduled retention sweep ([`retention_pass`]).
fn spawn_retention_sweep(
    engine: Arc<conn_engine::SqliteEngine>,
    turn_hub: Option<Arc<conn_engine::ThreadActorHub>>,
    state_dir: PathBuf,
    retention_days: u64,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut delay = Duration::from_secs(30);
        loop {
            tokio::time::sleep(delay).await;
            delay = Duration::from_secs(6 * 3600);
            let store = turn_hub.as_ref().map(|hub| Arc::clone(hub.store()));
            retention_pass(&engine, store, &state_dir, retention_days).await;
        }
    })
}

/// One pass runs the engine's sweep of `engine.sqlite`
/// ([`conn_engine::SqliteEngine::maintenance_sweep`]), then, with a turn store, its retention
/// ([`conn_engine::run_retention_sweep`]), which reads the legacy store the first pass cleaned,
/// then the Antigravity files of the threads both left expired or deleted, and its logs
/// ([`conn_provider_acp::sweep_antigravity`]). Without a turn store that last step still runs,
/// for deleted threads and the logs.
async fn retention_pass(
    engine: &conn_engine::SqliteEngine,
    store: Option<Arc<conn_engine::TurnStore>>,
    state_dir: &Path,
    retention_days: u64,
) {
    match engine.maintenance_sweep(retention_days).await {
        Ok(rep) => eprintln!(
            "conn-server: engine sweep ({retention_days}d): pruned {} events, cleaned {} threads ({} events), pruned {} receipts, vacuumed {}, released {} pages, deferred {}, checkpointed {}, {} -> {} B",
            rep.events_pruned,
            rep.threads_cleaned,
            rep.thread_events_deleted,
            rep.receipts_pruned,
            rep.vacuumed,
            rep.pages_released,
            rep.reclaim_deferred,
            rep.checkpointed,
            rep.bytes_before,
            rep.bytes_after,
        ),
        Err(err) => eprintln!("conn-server: engine sweep error: {err}"),
    }
    let max_cold_bytes = conn_engine::ColdPackStore::configured_max_bytes();
    let state_dir = state_dir.to_owned();
    let swept = tokio::task::spawn_blocking(move || {
        let v2 = state_dir.join("engine.sqlite");
        let now_ms = || {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        };
        let turns = store.as_deref().map(|store| {
            conn_engine::run_retention_sweep(
                store,
                Some(&v2),
                now_ms(),
                retention_days,
                max_cold_bytes,
            )
        });
        match turns {
            Some(Ok(rep))
                if rep.cold_files_removed > 0
                    || rep.threads_stubbed > 0
                    || rep.receipts_pruned > 0 =>
            {
                eprintln!(
                    "conn-server: retention sweep ({retention_days}d): removed {} cold packs ({} B), stubbed {} threads, pruned {} receipts",
                    rep.cold_files_removed,
                    rep.cold_bytes_freed,
                    rep.threads_stubbed,
                    rep.receipts_pruned,
                );
            }
            Some(Err(err)) => eprintln!("conn-server: retention sweep error: {err}"),
            _ => {}
        }
        let swept = conn_provider_acp::sweep_antigravity(&state_dir, &|| {
            conn_engine::retention_evidence(store.as_deref(), Some(&v2), now_ms(), retention_days)
        });
        match swept {
            Ok(rep) if rep != conn_provider_acp::AntigravitySweep::default() => eprintln!(
                "conn-server: Antigravity sweep ({retention_days}d): emptied {} thread folders, removed {} generated files, {} legacy conversations and {} logs ({} B), {} in use, {} failed",
                rep.slots_removed,
                rep.generated_files_removed,
                rep.legacy_conversations_removed,
                rep.logs_removed,
                rep.bytes_freed,
                rep.busy,
                rep.failed,
            ),
            Ok(_) => {}
            Err(err) => eprintln!("conn-server: Antigravity sweep error: {err}"),
        }
    })
    .await;
    if let Err(err) = swept {
        eprintln!("conn-server: retention sweep stopped: {err}");
    }
}

struct StopParts<'a> {
    quic_listener: Option<crate::quic::QuicListener>,
    settlement: Option<tokio::task::JoinHandle<()>>,
    retention_sweep: Option<tokio::task::JoinHandle<()>>,
    worktree_cleanup: Option<crate::worktree_cleanup::Running>,
    host: &'a Host,
    terminals: &'a conn_terminal::TerminalManager,
    mcp: Option<&'a conn_mcp::McpService>,
    engine: &'a dyn Engine,
    turn_hub: Option<&'a conn_engine::ThreadActorHub>,
    laravel_app: &'a crate::laravel_app::AppHandle,
}

/// Stops a running server's parts, one after the other. The order is the point: each step
/// says why it sits where it does, and a new part's stop gets its own line at the place its
/// needs give it. On a signal the caller has already marked the shutdown on the engine and
/// told the listener to stop.
async fn stop_in_order(parts: StopParts<'_>) {
    let StopParts {
        quic_listener,
        settlement,
        retention_sweep,
        worktree_cleanup,
        host,
        terminals,
        mcp,
        engine,
        turn_hub,
        laravel_app,
    } = parts;
    // Stop QUIC ingress before draining settlement/engine so no new QUIC RPC enters shutdown.
    // Its bounded flush also carries the sessions' `1012` closes out before the process exits.
    if let Some(quic) = quic_listener {
        quic.stop().await;
    }
    // Settlement and compaction stop before the engine does, so neither dispatches into it.
    if let Some(settlement) = settlement {
        settlement.abort();
        let _ = settlement.await;
    }
    // The retention sweep writes into the engine and the turn store, so it stops before both.
    if let Some(sweep) = retention_sweep {
        sweep.abort();
        let _ = sweep.await;
    }
    let hooks = host.hooks();
    if let Some(idle) = hooks.and_then(|h| h.idle_compaction.as_ref()) {
        idle.shutdown().await;
    }
    // No removal starts once the server stops; one under way ends before terminals and
    // sessions drain.
    if let Some(cleanup) = worktree_cleanup {
        cleanup.stop().await;
    }
    // Shells and provider processes end with their whole process groups, so nothing they
    // started outlives the server.
    terminals.shutdown().await;
    // Remote task followers stop before the engine closes, so none settles a task or wakes a
    // parent during shutdown. Unbounded: a follower stops at its next await, and a write the
    // engine already took must commit before the engine closes.
    if let Some(mcp) = mcp {
        mcp.stop_remote_tasks().await;
    }
    let features = hooks.map(|h| &h.features);
    // Cancel scheduler timer/outcome waits and drain completion writes already under way
    // before closing the engine and app.sqlite pool.
    if let Some(scheduled) = features.and_then(|f| f.scheduled_tasks.as_ref()) {
        scheduled.stop().await;
    }
    engine.shutdown().await;
    // Flush dirty active_draft checkpoints and stop ThreadActor tasks after the v2 engine stops.
    if let Some(hub) = turn_hub {
        hub.shutdown().await;
    }
    // The feature services with something to stop, after the engine's sessions that used them.
    if let Some(preview) = features.and_then(|f| f.preview.as_ref()) {
        preview.shutdown().await;
    }
    // The threads' device sessions close, so they free their places on the host; bounded, so a
    // Mac that does not answer cannot hold the stop.
    if let Some(devices) = features.and_then(|f| f.devices.as_ref()) {
        let _ = tokio::time::timeout(Duration::from_secs(10), devices.close_all()).await;
    }
    // Close the embedded Laravel app's `app.sqlite` pool last, after the listener, engine,
    // and feature tasks that may read or write Laravel models have drained.
    laravel_app.shutdown().await;
}

/// Builds the feature services, in the order they need each other: the secret requests
/// before the scheduled tasks, which ask through them. Called once, after the engine opens:
/// the secret requests, the scheduled tasks and the annotations are built on it. `Deps`, the
/// engine host and `/mcp` hold the one result. An inert copy's scheduled tasks start no timer.
async fn feature_services(
    state_dir: &Path,
    laravel_app: &crate::laravel_app::AppHandle,
    environment: &Arc<Environment>,
    engine: &Arc<dyn Engine>,
    inert: bool,
    tool_results: conn_provider::McpToolResults,
) -> Result<crate::feature_ports::ServerFeatures, String> {
    let secrets = crate::services::secrets::SecretRequests::new(
        laravel_app.clone(),
        state_dir,
        engine.clone(),
        Arc::new(crate::services::clock::SystemClock),
    );
    let scheduled_tasks =
        crate::services::scheduled::ScheduledTasks::start(crate::services::scheduled::Config {
            app: laravel_app.clone(),
            state_dir: state_dir.to_owned(),
            clock: Arc::new(crate::services::clock::SystemClock),
            zone: crate::services::scheduled::TimeZone::system(),
            runner: Arc::new(crate::services::scheduled::EngineRunner::new(
                engine.clone(),
            )),
            secret_requests: Some(secrets.clone()),
            start_timer: !inert,
        })
        .await?;
    let projects = crate::services::annotations::EngineProjects::new(engine.clone())
        .serving(environment.cwd.clone());
    let annotations = crate::services::annotations::Annotations::new(
        laravel_app.clone(),
        state_dir,
        Arc::new(crate::services::clock::SystemClock),
        Arc::new(projects.clone()),
    );
    // The Orbit Project's checkout keeps its annotations in the Orbit Hub (8D-1a Pt2c-i). An
    // inert copy must not write to the Hub as the original.
    let mut annotation_delivery = None;
    if !inert {
        let client = crate::orbit_link::HubAnnotationClient::for_server();
        if let Err(error) = &client {
            // Managed projects then fail loudly; they never fall back to SQLite.
            eprintln!("conn-server: annotations reach no Orbit Hub: {error}");
        }
        annotation_delivery = client.as_ref().ok().cloned();
        let hub = crate::hub_annotations::HubAnnotations::new(
            client,
            environment,
            Arc::new(projects),
            engine.clone(),
        );
        annotations.manage_with(Arc::new(hub))?;
    }
    let retired = state_dir.to_owned();
    tokio::task::spawn_blocking(move || conn_devices::remove_retired_access(&retired))
        .await
        .map_err(|error| format!("removing retired device access stopped: {error}"))?;
    // Every field by name: a new service fails to compile until it has its line here.
    Ok(crate::feature_ports::ServerFeatures {
        preview: Some(conn_preview::tabs::Preview::new(state_dir.to_owned())),
        panels: Some(crate::services::panels::PanelBroker::default()),
        secrets: Some(secrets),
        test_logins: Some(crate::services::test_logins::TestLogins::new(
            laravel_app.clone(),
            state_dir,
        )),
        scheduled_tasks: Some(scheduled_tasks),
        annotations: Some(annotations),
        annotation_delivery,
        devices: crate::orbit_link::mac_access().map(conn_devices::Devices::new),
        tool_results: Some(tool_results),
    })
}

/// Gives the host its services built on the engine, then starts the effects the engine held,
/// the ones its recovery replays too: no effect finds a service missing. A resumed session
/// keeps the `/mcp` credential it opens with, so `hooks.mcp` must already answer on the address
/// this server listens on.
pub(crate) fn start_effects(host: &Host, engine: &SqliteEngine, hooks: EngineHooks) {
    if host.attach(hooks).is_err() {
        eprintln!("conn-server: the engine host's services were already attached");
    }
    engine.start_effects();
}

/// A start-up step that failed: print why and exit with status 1 instead of a panic.
pub fn or_exit<T, E: std::fmt::Display>(result: Result<T, E>, what: &str) -> T {
    match result {
        Ok(value) => value,
        Err(error) => {
            eprintln!("conn-server: {what}: {error}");
            std::process::exit(1);
        }
    }
}

/// Resolves on SIGTERM or SIGINT.
async fn shutdown_signal() -> &'static str {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = or_exit(signal(SignalKind::terminate()), "cannot handle SIGTERM");
        let mut int = or_exit(signal(SignalKind::interrupt()), "cannot handle SIGINT");
        tokio::select! {
            _ = term.recv() => "SIGTERM",
            _ = int.recv() => "SIGINT",
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
        "Ctrl-C"
    }
}

#[cfg(test)]
mod stored_grok_settings_tests {
    use super::stored_grok_settings;

    /// Finding 6: Grok starts with the stored settings, not the default (off).
    #[test]
    fn grok_starts_with_the_stored_settings() {
        let dir = std::env::temp_dir().join(format!(
            "conn-serve-grok-{}-{}",
            std::process::id(),
            conn_support::uuid_v4()
        ));
        std::fs::create_dir_all(&dir).expect("dir");
        assert!(!stored_grok_settings(&dir).enabled, "no file: off");
        std::fs::write(
            dir.join("settings.json"),
            r#"{"providerInstances":{"grok":{"driver":"grok","enabled":true,
                "config":{"binaryPath":"/opt/grok"}}}}"#,
        )
        .expect("settings");
        let settings = stored_grok_settings(&dir);
        // Upstream's legacy map turns Grok on too, before the settings store migrates the file.
        std::fs::write(
            dir.join("settings.json"),
            r#"{"providers":{"grok":{"enabled":true,"binaryPath":"/opt/legacy-grok"}}}"#,
        )
        .expect("settings");
        let legacy = stored_grok_settings(&dir);
        std::fs::write(dir.join("settings.json"), "{not json").expect("settings");
        let broken = stored_grok_settings(&dir);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(settings.enabled);
        assert_eq!(settings.binary_path, "/opt/grok");
        assert!(legacy.enabled, "a legacy enable: on");
        assert_eq!(legacy.binary_path, "/opt/legacy-grok");
        assert!(!broken.enabled, "a broken file: off");
    }
}

#[cfg(test)]
mod retention_pass_tests {
    use super::*;

    /// The scheduled pass over real stores and folders: after the engine's cleanup the expired
    /// and the deleted thread's Antigravity folders go in the same pass, the recent, pinned and
    /// quiet ones stay whole, a folder in use goes in the next pass, and the shared account
    /// file is untouched.
    #[tokio::test(flavor = "current_thread")]
    async fn retention_pass_reclaims_expired_antigravity_folders() {
        use serde_json::json;
        use sha2::Digest;
        let sha = |text: &str| conn_support::hex::hex(&sha2::Sha256::digest(text.as_bytes()));
        let dir = std::env::temp_dir().join(format!("conn-agy-pass-{}", conn_support::uuid_v4()));
        let root = dir.join("project");
        std::fs::create_dir_all(&root).expect("project");
        let root = root.to_string_lossy().into_owned();
        let day = Duration::from_secs(86_400);
        let then = std::time::SystemTime::now() - day * 20;
        let since = then
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_millis();
        let clock = Arc::new(conn_engine::ManualClock::at(
            u64::try_from(since).expect("clock"),
        ));
        let mut config = EngineConfig::new(dir.join("engine.sqlite"));
        config.projects = vec![ProjectConfig {
            title: "Project".into(),
            workspace_root: root.clone(),
        }];
        config.clock = clock.clone();
        let engine = SqliteEngine::open(config).expect("engine");
        let send = |command: serde_json::Value| {
            let engine = &engine;
            async move {
                let command = conn_contract::from_json(command).expect("command");
                engine.dispatch(command).await.expect("dispatch");
            }
        };
        let profile = dir.join("providers/antigravity").join(sha("antigravity"));
        let token = profile.join("antigravity-acp/antigravity-oauth-token");
        std::fs::create_dir_all(profile.join("antigravity-acp")).expect("shared");
        std::fs::write(&token, "synthetic-oauth-secret").expect("token");
        let slot = |thread: &str| profile.join("threads").join(&sha(thread)[..24]);
        let all = [
            "settled", "archived", "busy", "deleted", "pinned", "quiet", "recent",
        ];
        for thread in all {
            if thread == "recent" {
                clock.advance(day * 20);
            }
            send(
                json!({"type":"thread.create","commandId":format!("create-{thread}"),
                "threadId":thread,"projectId":SqliteEngine::project_id_for(&root),"title":thread,
                "modelSelection":{"instanceId":"antigravity","model":"antigravity-default"},
                "runtimeMode":"auto","interactionMode":"default","branch":null,
                "worktreePath":null,"createdBy":"user","creationSource":"web"}),
            )
            .await;
            let end = match thread {
                "quiet" => None,
                "archived" => Some("thread.archive"),
                "deleted" => Some("thread.delete"),
                _ => Some("thread.settle"),
            };
            if let Some(end) = end {
                send(json!({"type":end,"commandId":format!("end-{thread}"),"threadId":thread}))
                    .await;
            }
            if thread == "pinned" {
                send(
                    json!({"type":"thread.pin","commandId":"pin","threadId":thread,
                    "orderKey":"a0"}),
                )
                .await;
            }
            let db = slot(thread).join("conversations/c.db");
            std::fs::create_dir_all(slot(thread).join("conversations")).expect("slot");
            std::fs::write(slot(thread).join(".conn.lock"), "").expect("lock");
            std::fs::write(&db, "synthetic").expect("conversation");
            let file = std::fs::File::options().write(true).open(&db);
            file.expect("open").set_modified(then).expect("age");
        }
        let store = Arc::new(
            conn_engine::TurnStore::open(&dir.join("turns-v3.sqlite")).expect("turn store"),
        );
        let left = || {
            let mut left = all.to_vec();
            left.retain(|thread| slot(thread).join("conversations/c.db").exists());
            left
        };
        let agent = std::fs::File::options()
            .write(true)
            .open(slot("busy").join(".conn.lock"))
            .expect("lock");
        agent.try_lock().expect("held");
        // Without a turn store (`CONN_TURN_STORE=0`) nothing counts as expired, but a deleted
        // thread's folder that was in use is tried again, and the logs keep their bound.
        let deleted = std::fs::File::options()
            .write(true)
            .open(slot("deleted").join(".conn.lock"))
            .expect("lock");
        deleted.try_lock().expect("held");
        let log = profile.join("antigravity-acp/log/acp-server-conn-old.log");
        std::fs::create_dir_all(profile.join("antigravity-acp/log")).expect("logs");
        std::fs::write(&log, "log").expect("log");
        let file = std::fs::File::options().write(true).open(&log);
        file.expect("open").set_modified(then).expect("age");
        retention_pass(&engine, None, &dir, 14).await;
        assert_eq!(left(), all);
        assert!(!log.exists());
        deleted.unlock().expect("release");
        retention_pass(&engine, None, &dir, 14).await;
        assert_eq!(
            left(),
            ["settled", "archived", "busy", "pinned", "quiet", "recent"]
        );
        retention_pass(&engine, Some(store.clone()), &dir, 14).await;
        assert_eq!(left(), ["busy", "pinned", "quiet", "recent"]);
        agent.unlock().expect("release");
        retention_pass(&engine, Some(store.clone()), &dir, 14).await;
        assert_eq!(left(), ["pinned", "quiet", "recent"]);
        assert_eq!(
            std::fs::read_to_string(&token).expect("token"),
            "synthetic-oauth-secret"
        );
        engine.shutdown().await;
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(all(test, unix))]
mod quic_startup_tests {
    use std::{
        io::{Read, Write},
        net::{SocketAddr, TcpListener, TcpStream, UdpSocket},
        os::fd::{AsFd, OwnedFd},
        process::{Child, Command, Stdio},
        time::{Duration, Instant},
    };

    use super::*;

    /// Set in the child process that runs the server: its state folder.
    const DIR: &str = "CONN_TEST_QUIC_STARTUP_DIR";

    /// One HTTP GET, or `None` when nothing answered it.
    fn get(addr: SocketAddr, path: &str) -> Option<String> {
        let mut stream = TcpStream::connect(addr).ok()?;
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("timeout");
        let request = format!("GET {path} HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n");
        stream.write_all(request.as_bytes()).ok()?;
        let mut answer = Vec::new();
        let _ = stream.read_to_end(&mut answer);
        (!answer.is_empty()).then(|| String::from_utf8_lossy(&answer).into_owned())
    }

    /// A listener and a UDP socket on one port. Both are held from here on: a port that is only
    /// known to be free goes to whichever parallel test binds next.
    fn one_port() -> (TcpListener, UdpSocket) {
        for _ in 0..100 {
            let tcp = TcpListener::bind("127.0.0.1:0").expect("TCP port");
            if let Ok(udp) = UdpSocket::bind(tcp.local_addr().expect("address")) {
                return (tcp, udp);
            }
        }
        panic!("no port is free for both TCP and UDP");
    }

    /// This test again in a process of its own, where it runs the server: a refused start exits.
    /// The server takes `listener` over as its standard input, so the port closes when it exits.
    fn server(dir: &Path, listener: TcpListener, env: &[(&str, &str)]) -> Child {
        Command::new(std::env::current_exe().expect("test binary"))
            .args([
                "--exact",
                "serve::quic_startup_tests::a_server_without_its_quic_never_answers_http",
                "--nocapture",
            ])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", dir)
            .env(DIR, dir)
            .envs(env.iter().copied())
            .stdin(Stdio::from(OwnedFd::from(listener)))
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start the server process")
    }

    /// Polls `/health` and the descriptor until the server answers either or exits.
    fn first_answer(child: &mut Child, addr: SocketAddr) -> Option<String> {
        let deadline = Instant::now() + Duration::from_secs(60);
        while Instant::now() < deadline {
            for path in ["/health", "/.well-known/conn/environment"] {
                if let Some(answer) = get(addr, path) {
                    return Some(answer);
                }
            }
            if child.try_wait().expect("server process").is_some() {
                return None;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = child.kill();
        panic!("the server neither answered nor exited");
    }

    /// A UDP port in use, or an address variable that is no IP address, ends the start before
    /// HTTP answers. `CONN_QUIC=0` still serves HTTP, and advertises no QUIC.
    #[test]
    fn a_server_without_its_quic_never_answers_http() {
        if let Some(state_dir) = std::env::var_os(DIR).map(PathBuf::from) {
            let inherited = std::io::stdin().as_fd().try_clone_to_owned();
            let listener = TcpListener::from(inherited.expect("listener"));
            listener.set_nonblocking(true).expect("non-blocking");
            let options = ServeOptions {
                listen: listener.local_addr().expect("address"),
                cwd: state_dir.clone(),
                state_dir,
                projects: Vec::new(),
                label: None,
                session_idle: Default::default(),
                sdk_host: None,
                scratch_dir: None,
                model_manifest: Default::default(),
                status_notifier: Default::default(),
                mcp_tool_results: Default::default(),
                activated_listener: Some(listener),
            };
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime")
                .block_on(serve(options, Vec::new()));
            return;
        }
        let dir = std::env::temp_dir().join(format!("conn-serve-quic-{}", conn_support::uuid_v4()));
        std::fs::create_dir_all(&dir).expect("folder");

        for (env, reason) in [
            (vec![], "cannot bind udp"),
            (vec![("CONN_QUIC_HOST", "host.example")], "CONN_QUIC_HOST"),
            (
                vec![("CONN_QUIC_ALLOW_PEER", "192.0.2.0/24")],
                "CONN_QUIC_ALLOW_PEER",
            ),
        ] {
            let (listener, _taken) = one_port();
            let addr = listener.local_addr().expect("address");
            let mut child = server(&dir, listener, &env);
            assert_eq!(first_answer(&mut child, addr), None, "{reason}");
            let output = child.wait_with_output().expect("output");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.code(), Some(1), "{stderr}");
            assert!(
                stderr.contains("cannot start QUIC") && stderr.contains(reason),
                "{stderr}"
            );
        }

        let (listener, _taken) = one_port();
        let addr = listener.local_addr().expect("address");
        let mut child = server(&dir, listener, &[("CONN_QUIC", "0")]);
        let health = first_answer(&mut child, addr);
        let descriptor = get(addr, "/.well-known/conn/environment");
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(health.is_some_and(|answer| answer.starts_with("HTTP/1.1 200")));
        let descriptor = descriptor.expect("descriptor");
        assert!(descriptor.contains("environmentId"), "{descriptor}");
        assert!(!descriptor.contains("\"quic\""), "{descriptor}");
    }
}
