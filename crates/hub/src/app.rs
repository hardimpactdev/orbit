//! The laravel application: environment, SQLite, middleware, routes and the services the Hub
//! serves with.

use std::sync::Arc;

use laravel::Application;
use laravel::config::{
    Env,
    database::{ConnectionConfig, SqliteOptions},
};
use laravel::foundation::{ApplicationBuilder, StartupError};
use orbit_hub_core::ready::{self, ReadySubscribers};
use orbit_hub_core::state::GitHubWebhookSignal;

use crate::{AppState, Config, access::WireGuardNetwork, api, mcp, operations, presence};
use operations::auto_deploy::AutoDeployWake;
use orbit_extension::task_publication::{TaskPublicationHook, TaskPublished};
use orbit_hub_projects::github::actions::observe::ActionsObserver;

/// Hands a committed task publication to the Actions observer as a refresh of the published head. Never blocks.
struct PublicationHint(Arc<ActionsObserver>);

impl TaskPublicationHook for PublicationHint {
    fn published(&self, publication: TaskPublished) {
        self.0
            .refresh(publication.repository_id, Some(publication.head.as_str()));
    }
}

/// The settings passed into Laravel's environment. laravel-rust
/// also reads Laravel's names (`DB_*`, `LOG_CHANNEL`, `QUEUE_CONNECTION`) with its own allowed
/// values, so everything else is configured here from `ORBIT_*`.
const PASSED_THROUGH: [&str; 4] = [
    "APP_KEY",
    "APP_CIPHER",
    "APP_PREVIOUS_KEYS",
    orbit_extension::task_merge::TRUSTED_REVIEWERS_ENV,
];

use orbit_hub_core::app::database_file;
#[cfg(test)]
fn migrations() -> laravel::db::Migrations {
    // Ensure extensions are registered even when a test inspects migrations
    // before `configure()` runs in an isolated test process.
    crate::extensions::registry();
    orbit_hub_core::app::migrations()
}
pub use orbit_hub_core::app::{check_key, listen_address, migrate, migrate_pending, sqlite};

pub fn configure(listen: &str, env: Env, database: ConnectionConfig) -> ApplicationBuilder {
    crate::extensions::registry();
    with_hub_services(orbit_hub_core::app::configure(listen, env, database))
}

fn with_hub_services(app: ApplicationBuilder) -> ApplicationBuilder {
    app.with_services(|services| {
        #[cfg(test)]
        services.singleton(|_| async {
            use crate::{
                github::release,
                hub_release::{Service, Settings},
            };
            Ok(Service {
                settings: Settings::from_config("unused.db", "127.0.0.1:8080", 3)
                    .expect("valid Hub release test settings"),
                source: release::Settings::new(
                    release::DEFAULT_REPOSITORY,
                    release::DEFAULT_CHECK.into(),
                )
                .expect("valid Hub release test source"),
                wake: Default::default(),
            })
        });
        #[cfg(test)]
        services.singleton(|_| async {
            Ok(crate::hub_release::macos_signing::TestProofOverride::default())
        });
        services.singleton(|_| async { Ok(AutoDeployWake::default()) });
        services.singleton(|_| async {
            orbit_provider_releases::Feeds::from_env()
                .map_err(|error| laravel::Error::msg(error.to_string()))
        });
        // The Actions observer; webhook and publication hints ask it for a refresh.
        services.singleton(|_| async { Ok(ActionsObserver::default()) });
        // A committed task publication asks the observer to refresh the published head.
        services.singleton_as(|app| async move {
            let observer = app.resolve::<ActionsObserver>().await?;
            Ok(Arc::new(PublicationHint(observer)) as Arc<dyn TaskPublicationHook>)
        });
        services.singleton(|_| async { Ok(orbit_github_api::GitHubApi::laravel()) });
        services.singleton(|_| async { Ok(crate::github::read_cache::ReadCache::default()) });
        services.singleton(|_| async {
            Ok(orbit_hub_projects::github::pull_requests::observe::PrObserver::default())
        });
        services.singleton(|_| async {
            Ok(orbit_hub_projects::github::scaleset::MacosScaleSetHub::default())
        });
        for extension in crate::extensions::registry().iter() {
            extension.services(services);
        }
        services.singleton_as(|app| async move {
            let state = app.resolve::<AppState>().await?;
            let github_api = app.resolve::<orbit_github_api::GitHubApi>().await?;
            Ok(
                Arc::new(crate::extension_host::host(state, (*github_api).clone()))
                    as Arc<dyn orbit_extension::Host>,
            )
        });
        // `orbit_extension::transaction` opens extension transactions through `db::transaction`.
        services.singleton_as(|_| async {
            Ok(Arc::new(orbit_hub_core::extension_host::HubTransactions)
                as Arc<dyn orbit_extension::Transactions>)
        });
    })
    .with_routing(|routing, _| {
        routing.routes(api::routes);
    })
}

/// Installs the application router for MCP dispatch after the HTTP routes are built.
#[cfg(not(test))]
pub(crate) fn with_mcp(builder: ApplicationBuilder) -> Result<Application, StartupError> {
    let dispatch = mcp::Dispatch::default();
    let app = builder
        .with_services({
            let dispatch = dispatch.clone();
            move |services| {
                services.singleton(move |_| {
                    let dispatch = dispatch.clone();
                    async move { Ok(dispatch) }
                });
            }
        })
        .try_create()?;
    dispatch.install(&app);
    Ok(app)
}

/// Keep the test router alive until the test thread exits. A singleton would form a cycle
/// through the router back to the application, holding SQLite files open across tests.
/// A transient binding upgrades the weak reference on whichever worker handles the request.
#[cfg(test)]
pub(crate) fn with_mcp(builder: ApplicationBuilder) -> Result<Application, StartupError> {
    thread_local! {
        static ROUTERS: std::cell::RefCell<Vec<Arc<mcp::Dispatch>>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    let dispatch = Arc::new(mcp::Dispatch::default());
    let weak = Arc::downgrade(&dispatch);
    let app = builder
        .with_services(move |services| {
            services.bind_as(move |_| {
                let dispatch = weak.upgrade();
                async move {
                    dispatch.ok_or_else(|| laravel::Error::msg("MCP test Hub has shut down"))
                }
            });
        })
        .try_create()?;
    dispatch.install(&app);
    ROUTERS.with_borrow_mut(|routers| routers.push(dispatch));
    Ok(app)
}

/// The application without the serving parts, for a one-off command on the Hub's database
/// at `db_path`. It runs no migration: the serving Hub owns the schema.
pub fn tool(db_path: &str, network: WireGuardNetwork) -> Application {
    tool_with_database(sqlite(db_path), Some(network))
}

/// [`tool`] on a database that nothing serves, without a WireGuard network.
pub(crate) fn offline_tool(db_path: &std::path::Path, read_only: bool) -> Application {
    let options = SqliteOptions::new()
        .filename(database_file(db_path))
        .read_only(read_only);
    tool_with_database(ConnectionConfig::sqlite(options).max_connections(1), None)
}

fn tool_with_database(
    database: ConnectionConfig,
    network: Option<WireGuardNetwork>,
) -> Application {
    let env = Env::from_iter(
        PASSED_THROUGH
            .into_iter()
            .filter_map(|name| std::env::var(name).ok().map(|value| (name, value))),
    );
    crate::extensions::registry();
    let app = orbit_hub_core::app::configure_without_network("127.0.0.1:0", env, database);
    with_hub_services(app)
        .with_config(move |config, _| {
            if let Some(network) = network {
                config.set(network);
                // A command that migrates knows the serving host as the Hub does.
                if let Ok(Some(serving)) = orbit_hub_core::state::Serving::from_env(network) {
                    config.set(serving);
                }
            }
        })
        .create()
}

/// The serving Hub: the application, the state it shares, migrations, resumed Operations and
/// the presence and node state view.
pub fn serve(
    config: Config,
    release_source: crate::github::release::Settings,
    asset_origin: Option<orbit_hub_core::release_assets::AssetOrigin>,
) -> Result<Application, StartupError> {
    let env = Env::from_iter(
        PASSED_THROUGH
            .into_iter()
            .filter_map(|name| std::env::var(name).ok().map(|value| (name, value))),
    );
    let listen = config.listen.clone();
    let database = orbit_hub_core::app::existing_sqlite(&config.db_path);
    let candidate_listen = config.listen.clone();
    let serving = config.serving.clone();
    let migrating_as = config.serving.clone();
    let network = config.wireguard_network;
    let trusted_proxies = config.trusted_proxies.clone();
    // Agents reach the release origin by name, so it is one of the Hub's hosts.
    let hub_hosts = match asset_origin.as_ref().and_then(|origin| origin.domain()) {
        Some(domain) => config.hub_hosts.clone().with(domain),
        None => config.hub_hosts.clone(),
    };
    let config = Arc::new(config);
    let builder = configure(&listen, env, database)
        .with_config(move |config, _| {
            config.set(network);
            config.set(trusted_proxies);
            config.set(hub_hosts);
            if let Some(serving) = migrating_as {
                config.set(serving);
            }
            if let Some(origin) = &asset_origin {
                config.set(origin.clone());
            }
        })
        .with_services(move |services| {
            let release_config = Arc::clone(&config);
            services.singleton(move |_| {
                let config = Arc::clone(&release_config);
                let source = release_source.clone();
                async move {
                    Ok(crate::hub_release::Service {
                        settings: crate::hub_release::Settings::from_config(
                            &config.db_path,
                            &config.listen,
                            config.release_keep,
                        )
                        .map_err(|err| laravel::Error::msg(format!("{err:#}")))?,
                        source,
                        wake: Default::default(),
                    })
                }
            });
            services.singleton(move |_| {
                let config = Arc::clone(&config);
                async move {
                    // A broker handoff whose source is this Hub serves the store the broker it dials needs.
                    crate::operations::relocate::nats::resume_local_source(std::path::Path::new(
                        &config.db_path,
                    ));
                    let state = AppState::connect(&config)
                        .await
                        .map_err(|err| laravel::Error::msg(format!("{err:#}")))?;
                    Ok(with_realtime_access_hook(with_access_hooks(state)))
                }
            });
        })
        .booted(async move |app| {
            check_key()?;
            let release = app.resolve::<crate::hub_release::Service>().await?;
            let provisional = crate::hub_release::candidate::stand_by(
                &candidate_listen,
                release.settings.database_path(),
                serving.as_ref(),
                async || {
                    let state = app
                        .resolve::<AppState>()
                        .await
                        .map_err(|err| anyhow::anyhow!("{err}"))?;
                    async_nats::jetstream::new(state.nats.clone())
                        .query_account()
                        .await
                        .map_err(|err| anyhow::anyhow!("NATS JetStream: {err}"))?;
                    Ok(())
                },
            )
            .await
            .map_err(|err| laravel::Error::msg(format!("release candidate: {err:#}")))?;
            // Until the release is confirmed, nothing changes that the Hub before this one needs to go on.
            let wires = match &provisional {
                Some(_) => Some(Arc::clone(&app.resolve::<AppState>().await?.wires)),
                None => None,
            };
            if let Some(wires) = &wires {
                wires.stand_by();
            }
            let stays = move || {
                if let Some(wires) = wires {
                    wires.stay();
                }
            };
            let start = async {
                migrate().await?;
                orbit_hub_core::release_pipelines::import_configured_file_on_startup().await;
                let rotated = crate::db::secrets::reencrypt().await?;
                if rotated > 0 {
                    tracing::info!(
                        values = rotated,
                        "encrypted secrets again with the current APP_KEY"
                    );
                }
                if let Some(serving) = &serving {
                    crate::access::record_serving(serving).await?;
                }
                let state = app.resolve::<AppState>().await?;
                // Uploads a stopped Hub left half way: no upload runs before the listener opens.
                // Purged screenshot files a failed unlink or a stopped Hub left are retried too.
                match state.screenshots.sweep().await {
                    Ok(swept) if swept == Default::default() => {}
                    Ok(swept) => {
                        tracing::info!(
                            uploads = swept.uploads,
                            purged = swept.purged,
                            "removed unfinished annotation screenshot uploads and purged files"
                        );
                    }
                    Err(err) => {
                        tracing::warn!(err = %err, "sweep annotation screenshot files");
                    }
                }
                // Before the listener opens: the release helper may drop that database once `/health` answers.
                crate::hub_release::backup::hold_original(release.settings.database_path())
                    .await
                    .map_err(|err| laravel::Error::msg(format!("release database: {err:#}")))?;
                // Every required listener subscribes before the NATS auth callout admits an agent, so no agent request
                // meets `NoResponders`. Each listener runs supervised: the Hub exits when one ends.
                let mut ready = ReadySubscribers::new(&state.nats);
                // Served after Operation recovery; subscribed now so their subjects already have responders.
                let mut recovered = ReadySubscribers::new(&state.nats);
                let requests = crate::websocket_apps::start(&state)
                    .await
                    .map_err(|err| laravel::Error::msg(format!("websocket registry: {err:#}")))?;
                crate::websocket_apps::sync(&state).await.map_err(|err| {
                    laravel::Error::msg(format!("publish websocket registry: {err:#}"))
                })?;
                ready.listen(
                    "websocket snapshots",
                    crate::websocket_apps::serve((*state).clone(), requests),
                );
                orbit_hub_core::node_requests::register_instance_inventory(&state, &mut ready)
                    .await
                    .map_err(|error| {
                        laravel::Error::msg(format!("Instance inventory: {error:#}"))
                    })?;
                orbit_hub_core::node_requests::register_firewall_confirmation(&state, &mut ready)
                    .await
                    .map_err(|error| {
                        laravel::Error::msg(format!("firewall confirmation: {error:#}"))
                    })?;
                orbit_hub_core::process_states::register(&state, &mut ready)
                    .await
                    .map_err(|error| laravel::Error::msg(format!("Process states: {error:#}")))?;
                let requests = crate::conn_relay::start(&state).await.map_err(|error| {
                    laravel::Error::msg(format!("Conn relay inventory: {error:#}"))
                })?;
                ready.listen("Conn relay inventory", crate::conn_relay::serve(requests));
                let policy = orbit_hub_core::egress::start(&state)
                    .await
                    .map_err(|error| laravel::Error::msg(format!("egress policy: {error:#}")))?;
                let egress = policy.bus_requests();
                ready.listen("egress policy", policy.serve((*state).clone()));
                let managed_requests = crate::managed::start(&state).await.map_err(|error| {
                    laravel::Error::msg(format!("managed inventory: {error:#}"))
                })?;
                ready.listen("managed inventory", crate::managed::serve(managed_requests));
                let movers = orbit_hub_core::node_wire::start(&state)
                    .await
                    .map_err(|error| {
                        laravel::Error::msg(format!("NATS node identity subscription: {error}"))
                    })?;
                ready.listen(
                    "node identities",
                    orbit_hub_core::node_wire::serve((*state).clone(), movers),
                );
                // The relay serves node object reads and GitHub credentials.
                let node_requests =
                    crate::objects::node_requests(&state.nats, &state.subject_prefix)
                        .await
                        .map_err(|error| laravel::Error::msg(format!("node relay: {error:#}")))?;
                ready.listen(
                    "node relay",
                    crate::objects::serve_node_requests(
                        (*state).clone(),
                        |api, node, request| {
                            Box::pin(crate::github::credentials::answer(api, node, request))
                        },
                        node_requests,
                    ),
                );
                let pulls = crate::realtime::replay::start(&state)
                    .await
                    .map_err(|error| {
                        laravel::Error::msg(format!("NATS event replay: {error:#}"))
                    })?;
                ready.listen(
                    "event replay",
                    crate::realtime::replay::serve((*state).clone(), pulls),
                );
                let receipts = state
                    .bus
                    .setup()
                    .await
                    .map_err(|err| laravel::Error::msg(format!("NATS JetStream: {err:#}")))?;
                orbit_hub_core::bulk::know_names(&state).await?;
                let router = (*state).clone();
                // Without receipts no Operation can finish.
                ready.listen("receipt consumer", async move {
                    let fate = |order: String| async move {
                        let Some(op) = order.split('.').next().and_then(|id| id.parse().ok())
                        else {
                            return orbit_hub_core::bus::ReceiptFate::Drop;
                        };
                        let operation = crate::db::get_operation(op).await;
                        orbit_hub_core::bus::ReceiptFate::of(
                            &order,
                            operation.map(|op| op.map(|op| op.status)),
                        )
                    };
                    router.bus.route_receipts(receipts, fate).await
                });
                // Without it no Schedule run is recorded.
                let runs = crate::schedule_runs::subscribe(&state)
                    .await
                    .map_err(|err| {
                        laravel::Error::msg(format!("Schedule run listener: {err:#}"))
                    })?;
                recovered.listen("Schedule run listener", crate::schedule_runs::serve(runs));
                let notices = crate::power_notices::subscribe(&state)
                    .await
                    .map_err(|err| {
                        laravel::Error::msg(format!("power notice listener: {err:#}"))
                    })?;
                recovered.listen(
                    "power notice listener",
                    crate::power_notices::serve((*state).clone(), notices),
                );
                // Made now; read once the extensions reconciled their interrupted Operations.
                let observations = crate::conn_relay::start_observations(&state)
                    .await
                    .map_err(|error| {
                        laravel::Error::msg(format!("Conn observations: {error:#}"))
                    })?;
                recovered.listen(
                    "Conn observation consumer",
                    crate::conn_relay::serve_observations((*state).clone(), observations),
                );
                ready
                    .start()
                    .await
                    .map_err(|err| laravel::Error::msg(format!("NATS listeners: {err:#}")))?;
                // Opened last: without the callout no agent can connect.
                let callout = crate::nats_auth::subscribe(&state.nats)
                    .await
                    .map_err(|err| laravel::Error::msg(format!("NATS auth callout: {err:#}")))?;
                state
                    .nats
                    .flush()
                    .await
                    .map_err(|err| laravel::Error::msg(format!("NATS auth callout: {err:#}")))?;
                laravel::task::spawn(ready::supervise(
                    "NATS auth callout",
                    crate::nats_auth::serve((*state).clone(), callout),
                ));
                // Presence and node state first: the view is seeded from the KV buckets before a resumed job or a request
                // reads it, so every node that is online counts as online from the start.
                presence::start(&state)
                    .await
                    .map_err(|err| laravel::Error::msg(format!("NATS KV: {err:#}")))?;
                crate::api::github::spawn_webhook_catchup((*state).clone());
                laravel::task::spawn(crate::api::github::observe_webhook_events((*state).clone()));
                let unsettled = crate::api::routes::unsettled_nodes().await?;
                operations::resume(&state).await?;
                crate::api::routes::restore_recorded(&state, unsettled).await;
                if let Err(error) = crate::api::converge::reconcile_macs(&state).await {
                    tracing::warn!(%error, "could not check the Macs' settings at startup");
                }
                // Grants and addresses may have changed while the Hub was down.
                state.reconcile_terminals(None);
                // Reconcile desired peer policy once after startup KV seeding so a Mac departure that
                // happened while the Hub was down withdraws its direct peer; digest comparison
                // suppresses delivery when nothing changed.
                laravel::task::spawn({
                    let state = (*state).clone();
                    async move { crate::vpn::refresh_peers(&state).await }
                });
                laravel::task::spawn(orbit_hub_core::firewall::exposures::supervise(
                    (*state).clone(),
                ));
                // A Cluster Router LAN change the restart interrupted finishes holding its Cluster, as its request did.
                laravel::task::spawn(operations::clusters::resume_router_lan_changes(
                    (*state).clone(),
                ));
                laravel::task::spawn(operations::clusters::resume_departures((*state).clone()));
                let macos_hub = app
                    .resolve::<orbit_hub_projects::github::scaleset::MacosScaleSetHub>()
                    .await?;
                laravel::task::spawn(
                    orbit_hub_projects::github::scaleset::reconcile_quarantined_macos_on_startup(
                        (*state).clone(),
                        (*macos_hub).clone(),
                    ),
                );
                // Only after resume has restored the seed holds of every running copy.
                laravel::task::spawn(orbit_hub_instances::operations::replicas::recover(
                    (*state).clone(),
                ));
                // Only after resume ended the refreshes the restart interrupted.
                orbit_hub_instances::api::instances::replicas::retry_all((*state).clone());
                let deploys = (*state).clone();
                let wake = app.resolve::<AutoDeployWake>().await?;
                laravel::task::spawn(async move {
                    operations::auto_deploy::run(deploys, &wake).await;
                });
                // Observation only: its startup pass runs in the background and a failure stays inside it.
                let observer = app.resolve::<ActionsObserver>().await?;
                let github_api = state.github_api.to_string();
                laravel::task::spawn(async move { observer.run(&github_api).await });
                let pr_observer = app
                    .resolve::<orbit_hub_projects::github::pull_requests::observe::PrObserver>()
                    .await?;
                let pr_read_cache = app
                    .resolve::<crate::github::read_cache::ReadCache>()
                    .await?;
                let pr_github_api = state.github_api.to_string();
                laravel::task::spawn(async move {
                    pr_observer
                        .run(pr_github_api, (*pr_read_cache).clone())
                        .await;
                });
                laravel::task::spawn(crate::hub_release::automation::run(
                    (*state).clone(),
                    (*release).clone(),
                ));
                crate::node_maintenance::recover_receipts().await?;
                laravel::task::spawn(crate::node_maintenance::schedule((*state).clone()));
                laravel::task::spawn(crate::provider_rollout::schedule((*state).clone()));
                // Serving process only: hourly encrypted Hub backup to private S3 (a no-op until configured).
                laravel::task::spawn(crate::hub_backup::schedule());
                // Extension workflows inspect the final status of interrupted Operations.
                for extension in crate::extensions::registry().iter() {
                    crate::extensions::reconcile_runtime(extension.slug()).await;
                }
                crate::extensions::schedule::start()?;
                // Only after resume ended the interrupted Operations, and with the extensions ready: a recovered run may
                // start its Operation again.
                if let Some(time) = crate::node_maintenance::window() {
                    laravel::task::spawn(crate::provider_check::Nightly::new(time).run());
                }
                orbit_hub_schedules::scheduler::recover(&state).await?;
                laravel::task::spawn(orbit_hub_schedules::scheduler::run((*state).clone()));
                laravel::task::spawn(orbit_hub_instances::api::instances::schedule_runs::run(
                    (*state).clone(),
                ));
                recovered
                    .start()
                    .await
                    .map_err(|err| laravel::Error::msg(format!("NATS listeners: {err:#}")))?;
                // The bulk lane beside the NATS object buckets; it stays its own concern when it cannot open.
                laravel::task::spawn(orbit_hub_core::bulk::serve((*state).clone()));
                laravel::task::spawn(orbit_hub_core::node_wire::resume((*state).clone()));
                // Node intermediates renew before they run out, converge or not; a lost timer loses only renewals.
                laravel::task::spawn(crate::pki::renewal::run((*state).clone()));
                // So do the public certificates of private Routes, which also follow the node that answers clients.
                laravel::task::spawn(crate::api::routes::certificate::run((*state).clone()));
                let progress = (*state).clone();
                laravel::task::spawn(async move {
                    // Phase reports only add detail; a lost listener loses no Operation.
                    if let Err(err) = operations::progress::run(progress).await {
                        tracing::error!(%err, "progress listener ended");
                    }
                });
                // Before the Hub is on the bus, and after the recovery that some of the answers wait for.
                answer_over_bus(&state, egress);
                // Beside NATS, which serves the fleet with or without it: it never holds up or ends a start of the Hub.
                laravel::task::spawn(orbit_hub_core::bus_link::follow((*state).clone()));
                // Record events only inform clients; a lost publisher loses no state.
                laravel::task::spawn(crate::realtime::run((*state).clone()));
                tracing::info!(subjects = %state.subject_prefix, "orbit-hub started");
                Ok(())
            };
            crate::hub_release::candidate::start(provisional, Box::pin(start), stays).await
        });
    with_mcp(builder)
}

fn not_schedulable() -> api::ApiError {
    api::ApiError::validation("spec", "Orbit does not schedule this Operation")
}

fn with_access_hooks(mut state: AppState) -> AppState {
    *state.hooks = orbit_hub_core::state::Hooks {
        resolve_bootstrap_agent: Some(|state, architecture| {
            Box::pin(crate::hub_release::agent_assets::ensure_bootstrap_agent(
                state,
                architecture,
            ))
        }),
        verify_darwin_agent_pin: Some(|state, desired_version, release| {
            Box::pin(crate::hub_release::agent_assets::verify_darwin_pin(
                state,
                desired_version,
                release,
            ))
        }),
        verify_darwin_app_bundle_capable: Some(|state, node, running_commit| {
            Box::pin(
                crate::hub_release::agent_assets::verify_darwin_app_bundle_capable(
                    state,
                    node,
                    running_commit,
                ),
            )
        }),
        cluster_routes: Some(|state, step, members| {
            use orbit_hub_core::state::ClusterRoutesStep;

            match step {
                ClusterRoutesStep::Settle => {
                    Box::pin(operations::clusters::settle_routers(state, members))
                }
                ClusterRoutesStep::Refresh => {
                    Box::pin(operations::clusters::refresh_routes(state, members))
                }
            }
        }),
        clear_departed_clusters: Some(|state, node| {
            Box::pin(operations::clusters::clear_abandoned(state, node))
        }),
        dns_outstanding: Some(|state| Box::pin(crate::vpn::dns_outstanding(state))),
        refresh_vpn: Some(|state| Box::pin(crate::vpn::refresh(state))),
        refresh_vpn_peers: Some(|state| Box::pin(crate::vpn::refresh_peers(state))),
        sync_cluster_lan: Some(|state, node| {
            Box::pin(crate::vpn::sync_cluster_lan_for(state, node))
        }),
        reconcile_mac: Some(crate::api::converge::reconcile_mac),
        reconcile_terminals: Some(crate::api::converge::reconcile_terminals),
        settle_release: Some(|op, outcome| {
            Box::pin(crate::hub_release::finish_hub_release(op, outcome))
        }),
        apply_websocket: Some(|state, node| {
            Box::pin(crate::api::websockets::apply_on(state, node))
        }),
        rebind_bridge: Some(|state, node| Box::pin(operations::rebind_bridge(state, node))),
        converge_runtimes: Some(operations::converge::converge_runtimes),
        server_pin: Some(|state, server, node| {
            Box::pin(operations::converge::server_pin(state, server, node))
        }),
        check_scheduled_operation: Some(|kind, project| {
            Box::pin(async move {
                match kind {
                    crate::provider_check::KIND => {
                        crate::provider_check::check_project(project).await
                    }
                    _ => Err(not_schedulable()),
                }
            })
        }),
        start_scheduled_operation: Some(|state, kind, project, run| {
            Box::pin(async move {
                match kind {
                    crate::provider_check::KIND => {
                        crate::provider_check::start_scheduled(state, project, run).await
                    }
                    _ => Err(not_schedulable()),
                }
            })
        }),
        publish_run: Some(|state, run| Box::pin(crate::task_publish::publish_run(state, run))),
        publish_mailpit: Some(|state, node| {
            Box::pin(async move {
                crate::api::routes::mailpit::Desired::new(state, node)?
                    .publish(state, "mailpit-publish")
                    .await
            })
        }),
        withdraw_mailpit: Some(|state, node, role, out| {
            Box::pin(crate::api::routes::mailpit::withdraw(
                state, node, role, out,
            ))
        }),
        create_github_webhook_route: Some(|state, domain, node, hub| {
            Box::pin(crate::api::routes::github_webhook::ensure(
                state, domain, node, hub,
            ))
        }),
        restore_github_webhook_route: Some(|state, previous| {
            Box::pin(crate::api::routes::github_webhook::restore(state, previous))
        }),
        destroy_github_webhook_routes: Some(|state, cleanup| {
            Box::pin(crate::api::routes::github_webhook::destroy(state, cleanup))
        }),
        catchup_github_webhooks: Some(crate::api::github::spawn_webhook_catchup),
        settle_split_grants: Some(
            orbit_hub_instances::operations::production::settle_reported_grants,
        ),
        wake_conn_server_rollout: Some(|state| {
            Box::pin(async move {
                if let Ok(release) = crate::hub_release::service().await {
                    crate::hub_release::conn_server::spawn_reconcile(state, (*release).clone());
                }
            })
        }),
        wake_fleet_rollout: Some(|| Box::pin(crate::hub_release::automation::wake())),
        github_webhook: Some(|signal| Box::pin(route_deployment_webhook(signal))),
        github_webhook_changed: Some(|| {
            Box::pin(async {
                if let Ok(wake) = laravel::container::resolve::<AutoDeployWake>().await {
                    wake.all();
                }
                if let Ok(release) = crate::hub_release::service().await {
                    release.wake.notify_one();
                }
            })
        }),
        refresh_replicas: Some(orbit_hub_instances::api::instances::replicas::refresh),
        retry_replicas: Some(orbit_hub_instances::api::instances::replicas::retry_on),
        retry_deferred_replicas: Some(
            orbit_hub_instances::api::instances::replicas::retry_deferred_all,
        ),
        egress_changed: None,
        wake_auto_deploy: Some(|id, reason| {
            Box::pin(async move {
                if let Ok(wake) = laravel::container::resolve::<AutoDeployWake>().await {
                    wake.instance(id, reason);
                }
            })
        }),
    };
    state.access_hooks = Arc::new(vec![
        Arc::new(operations::conn::AccessRemoval),
        Arc::new(orbit_hub_core::remote_control_revoke::AccessRemoval::new()),
    ]);
    state.orbit_app_delivery_wake = Some(Arc::new(|state, force| {
        laravel::task::spawn(async move {
            let local_storage_root = crate::hub_release::service()
                .await
                .ok()
                .and_then(|release| {
                    crate::hub_release::macos_signing::auto::retention_storage_root(
                        release.settings.database_path(),
                    )
                    .ok()
                });
            crate::hub_release::app_delivery::spawn_reconcile_with_force(
                state,
                local_storage_root,
                force,
            );
        });
    }));
    state.orbit_ios_delivery_wake = Some(Arc::new(|_state, force_tool_id| {
        crate::hub_release::ios_delivery::wake_reconcile(force_tool_id);
    }));
    state
}

/// Answers over the message bus from now on what the Hub answers its nodes over NATS. The AI Router answers its part itself
/// ([`orbit_proto::ask::NODE_ENDPOINTS`]).
pub(crate) fn answer_over_bus(state: &AppState, egress: orbit_hub_core::egress::BusRequests) {
    presence::answer_nodes(state);
    operations::progress::answer_nodes(state);
    orbit_hub_core::bus_orders::answer_nodes(state);
    crate::conn_relay::answer_inventory(state);
    crate::conn_relay::answer_chats(state);
    egress.answer_nodes(&state.asks);
    crate::managed::answer_nodes(state);
    orbit_hub_core::node_requests::answer_instance_inventory(state);
    orbit_hub_core::node_requests::answer_firewall_confirmation(state);
    orbit_hub_core::process_states::answer_nodes(state);
    crate::objects::answer_nodes(state, |api, node, request| {
        Box::pin(crate::github::credentials::answer(api, node, request))
    });
    crate::power_notices::answer_nodes(state);
    crate::schedule_runs::answer_nodes(state);
    crate::websocket_apps::answer_nodes(state);
}

async fn route_deployment_webhook(signal: GitHubWebhookSignal) -> api::ApiResult<bool> {
    let deploy = laravel::container::resolve::<AutoDeployWake>().await?;
    let release = crate::hub_release::service().await?;
    let (deploy, release) = tokio::join!(
        deploy.webhook(&signal),
        crate::hub_release::automation::webhook(&release, &signal),
    );
    Ok(deploy? | release?)
}

pub(crate) fn with_realtime_access_hook(mut state: AppState) -> AppState {
    let hooks = Arc::make_mut(&mut state.access_hooks);
    hooks.insert(0, Arc::new(crate::nats_auth::AccessRemoval));
    hooks.insert(1, Arc::new(orbit_hub_core::bus_link::AccessRemoval));
    state
}

#[cfg(test)]
fn private_test_dir() -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt as _;

    tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap()
}

/// Each test owns a writable copy. Restarts reopen that same file until the directory drops.
#[cfg(test)]
pub(crate) fn test_database() -> (tempfile::TempDir, std::path::PathBuf) {
    // Remove any directories still held by test routers when the test thread exits.
    thread_local! {
        static ROOT: tempfile::TempDir = private_test_dir();
    }
    let dir = ROOT.with(|root| tempfile::tempdir_in(root).unwrap());
    let path = dir.path().join("hub.db");
    initialize_test_database(&path);
    (dir, path)
}

/// A restarted Hub must see the previous Hub's writes, including its WAL.
#[cfg(test)]
fn initialize_test_database(path: &std::path::Path) {
    use std::io::Write as _;

    static TEMPLATE: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
    let mut file = match std::fs::File::create_new(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => return,
        Err(error) => panic!("create test database {}: {error}", path.display()),
    };
    let template = TEMPLATE.get_or_init(|| {
        // The synchronous builder can run inside a Tokio runtime. Give migrations their own runtime.
        std::thread::spawn(migrated_database)
            .join()
            .expect("build the Hub test database")
    });
    file.write_all(template).unwrap();
}

#[cfg(test)]
fn migrated_database() -> Vec<u8> {
    use laravel::crypt::{Cipher, Encrypter};

    let dir = private_test_dir();
    let path = dir.path().join("template.db");
    let env = Env::from_iter([
        ("APP_ENV", "testing".to_owned()),
        ("APP_KEY", Encrypter::generate_key(Cipher::Aes256Cbc)),
    ]);
    let app = configure(
        "127.0.0.1:8080",
        env,
        ConnectionConfig::new("sqlite::memory:").max_connections(1),
    )
    .create();
    laravel::testing::__run(app.scope(async || {
        migrate().await.unwrap();
        // VACUUM INTO produces a complete snapshot without a WAL or journal to copy.
        crate::hub_release::backup::vacuum(&path).await.unwrap();
    }));
    std::fs::read(path).unwrap()
}

/// The migrations that give the Hub's and Tasks' records their present names.
#[cfg(test)]
const PRESENT_NAMES: [&str; 3] = [
    "2026_12_26_120000_hub_release_names",
    "2026_12_26_950000_fold_factory_tables",
    orbit_hub_core::db::hub_names::AGENT_SLOT,
];

/// Migrates as the release before [`PRESENT_NAMES`] did, through the same migrations. Until [`to_present_names`], another
/// [`migrate`] still leaves the names as they are.
#[cfg(test)]
async fn migrate_to_former_names() -> laravel::Result<()> {
    migrate_without(&PRESENT_NAMES).await
}

/// The first migration that the release before the nodes' identities did not have.
#[cfg(test)]
const IDENTITIES: &str = orbit_hub_core::db::node_ids::upgrade::MIGRATION;

/// What the upgrade adds on top of the identities, in the order it runs: every migration after them, except the two that go
/// with them on the way back (`hub_release::candidate`). A new migration belongs here by its name alone.
#[cfg(test)]
pub(crate) fn built_on_identities() -> Vec<&'static str> {
    let undone = [
        IDENTITIES,
        orbit_hub_core::db::node_wire::MIGRATION,
        orbit_hub_core::db::replicas::LABELS_MIGRATION,
    ];
    let mut names = names_from(&migrations(), IDENTITIES);
    names.retain(|name| !undone.contains(name));
    names
}

/// The migrations of `all` from `boundary` on, in the order they run.
#[cfg(test)]
fn names_from(all: &laravel::db::Migrations, boundary: &str) -> Vec<&'static str> {
    use laravel_database::db::migrations::MigrationsInternals as _;
    let all = all.by_name();
    assert!(all.contains_key(boundary), "no migration `{boundary}`");
    all.into_keys().filter(|name| *name >= boundary).collect()
}

/// Migrates as a release without the migrations `names` did. It is from before [`IDENTITIES`], so it had none of the
/// migrations from there on either. Until [`to_present_names`], another [`migrate`] still leaves them out.
#[cfg(test)]
pub(crate) async fn migrate_without(names: &[&'static str]) -> laravel::Result<()> {
    leave_out_former(&migrations(), names).await?;
    migrate().await
}

/// Leaves out of `all` what the release of [`migrate_without`] did not have.
#[cfg(test)]
async fn leave_out_former(
    all: &laravel::db::Migrations,
    names: &[&'static str],
) -> laravel::Result<()> {
    let mut left_out = names_from(all, IDENTITIES);
    left_out.extend(names.iter().filter(|name| **name < IDENTITIES));
    leave_out(&left_out).await
}

/// Has a new database count the migrations `names` as done, so that [`migrate`] leaves them out until [`to_present_names`].
#[cfg(test)]
pub(crate) async fn leave_out(names: &[&'static str]) -> laravel::Result<()> {
    // Makes the `migrations` table and runs nothing.
    laravel_database::db::migrations::Migrator {
        connection: laravel::db::default_connection()?,
        migrations: &laravel::db::Migrations::default(),
    }
    .migrate(|_| {})
    .await?;
    for name in names {
        crate::db::sql("INSERT INTO migrations (migration, batch) VALUES (?1, 0)")?
            .bind(*name)
            .statement()
            .await?;
    }
    Ok(())
}

/// Leaves the database [`migrate_without`] made exactly as that release did: the next [`migrate`] upgrades it.
#[cfg(test)]
pub(crate) async fn to_present_names() -> laravel::Result<()> {
    crate::db::sql("DELETE FROM migrations WHERE batch = 0")?
        .statement()
        .await?;
    Ok(())
}

/// Upgrades a database as a release without the signing products' present names left it.
#[cfg(test)]
pub(crate) async fn upgrade_signing_product_names() {
    for undo in [
        "DROP TABLE macos_signing_replay_names",
        "DELETE FROM migrations WHERE migration = '2026_12_28_100000_signing_product_names'",
    ] {
        crate::db::sql(undo).unwrap().statement().await.unwrap();
    }
    migrate().await.unwrap();
}

/// A test application with a private database, a fresh key and an offline NATS client.
#[cfg(test)]
pub fn testing() -> Application {
    testing_with(|_| {})
}

/// [`testing`] after `change` adjusts the Hub's settings.
#[cfg(test)]
pub fn testing_with(change: fn(&mut AppState)) -> Application {
    testing_builder(change).create()
}

#[cfg(test)]
pub fn testing_mcp() -> Application {
    testing_mcp_with(|_| {})
}

#[cfg(test)]
pub fn testing_mcp_with(
    change: impl Fn(&mut AppState) + Clone + Send + Sync + 'static,
) -> Application {
    testing_mcp_from(testing_builder(change))
}

#[cfg(test)]
pub(crate) fn testing_mcp_from(builder: ApplicationBuilder) -> Application {
    let builder = builder.with_middleware(|middleware, _| {
        middleware.prepend(mcp_test_peer);
    });
    with_mcp(builder).expect("build the MCP test Hub")
}

/// Give Laravel's default in-process MCP test transport the serving fixture's peer address.
#[cfg(test)]
#[laravel::http::middleware]
async fn mcp_test_peer(
    mut request: laravel::http::Request,
    next: laravel::http::Next,
) -> laravel::http::Response {
    use axum::extract::ConnectInfo;
    use std::net::{Ipv4Addr, SocketAddr};

    if request.uri().path() == "/mcp"
        && request
            .extension::<ConnectInfo<SocketAddr>>()
            .is_some_and(|peer| peer.0 == SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
    {
        request
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from((api::tests::SERVING_IP, 0))));
    }
    next.run(request).await
}

#[cfg(test)]
pub(crate) fn testing_builder(
    change: impl Fn(&mut AppState) + Clone + Send + Sync + 'static,
) -> ApplicationBuilder {
    use laravel::crypt::{Cipher, Encrypter};

    let env = Env::from_iter([
        ("APP_ENV", "testing".to_owned()),
        ("APP_KEY", Encrypter::generate_key(Cipher::Aes256Cbc)),
    ]);
    let (dir, path) = test_database();
    configure("127.0.0.1:8080", env, sqlite(path.to_str().unwrap())).with_services(
        move |services| {
            services.instance(dir);
            let change = change.clone();
            services.singleton(move |_| {
                let change = change.clone();
                async move {
                    api::tests::seed_serving().await?;
                    let mut state = with_access_hooks(AppState::offline().await);
                    change(&mut state);
                    Ok(state)
                }
            });
        },
    )
}

/// A test Hub on the SQLite file `path`, whose orders `agent` takes: two of them in turn on one file are a Hub
/// and the same Hub after a restart.
#[cfg(test)]
pub fn testing_on(
    path: &std::path::Path,
    key: &str,
    agent: Arc<crate::bus::fake::Agent>,
) -> Application {
    testing_on_with(
        path,
        key,
        agent,
        Arc::new(crate::bootstrap::testing::FakeBootstrap::default()),
    )
}

/// [`testing_on`] with the SSH step `bootstrap` takes, so one stand-in sees the SSH steps of a Hub and of the same
/// Hub after a restart.
#[cfg(test)]
pub fn testing_on_with(
    path: &std::path::Path,
    key: &str,
    agent: Arc<crate::bus::fake::Agent>,
    bootstrap: Arc<crate::bootstrap::testing::FakeBootstrap>,
) -> Application {
    testing_on_changed(path, key, agent, bootstrap, |_| {})
}

/// [`testing_on_with`] after `change` adjusts the Hub's settings.
#[cfg(test)]
pub fn testing_on_changed(
    path: &std::path::Path,
    key: &str,
    agent: Arc<crate::bus::fake::Agent>,
    bootstrap: Arc<crate::bootstrap::testing::FakeBootstrap>,
    change: fn(&mut AppState),
) -> Application {
    testing_on_builder(path, key, agent, bootstrap, change).create()
}

/// [`testing_on_changed`] before it is created, for a test that adds services of its own.
#[cfg(test)]
pub(crate) fn testing_on_builder(
    path: &std::path::Path,
    key: &str,
    agent: Arc<crate::bus::fake::Agent>,
    bootstrap: Arc<crate::bootstrap::testing::FakeBootstrap>,
    change: impl Fn(&mut AppState) + Clone + Send + Sync + 'static,
) -> ApplicationBuilder {
    initialize_test_database(path);
    let env = Env::from_iter([
        ("APP_ENV", "testing".to_owned()),
        ("APP_KEY", key.to_owned()),
    ]);
    let file = path.to_path_buf();
    configure(
        "127.0.0.1:8080",
        env,
        sqlite(path.to_str().expect("a UTF-8 path")),
    )
    .with_services(move |services| {
        services.singleton(move |_| {
            let agent = Arc::clone(&agent);
            let bootstrap = Arc::clone(&bootstrap);
            let path = file.clone();
            let change = change.clone();
            async move {
                api::tests::seed_serving().await?;
                let mut state = with_access_hooks(AppState::offline().await);
                state.bus = Arc::new(
                    crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix)
                        .with_agent(agent),
                );
                state.bootstrap = bootstrap;
                // The presence bucket outlives a Hub: a Hub started again on the same file sees it.
                state.presence = crate::presence::Presence::bucket_for(&path);
                change(&mut state);
                Ok(state)
            }
        });
    })
}

#[cfg(test)]
mod tests {
    use laravel_database::db::migrations::MigrationsInternals as _;

    use super::*;

    #[test]
    fn mcp_test_router_releases_application_services_at_thread_exit() {
        struct Marker;
        let marker = std::thread::spawn(|| {
            let service = Arc::new(Marker);
            let marker = Arc::downgrade(&service);
            let app = testing_mcp_from(testing_builder(|_| {}).with_services(move |services| {
                services.instance_as(service);
            }));
            laravel::testing::__run(async {
                let _dispatch = app.resolve::<mcp::Dispatch>().await;
            });
            marker
        })
        .join()
        .unwrap();
        assert!(marker.upgrade().is_none(), "test application leaked");
    }

    /// The Hub connects Tasks' publication hook to the Actions observer: a committed publication asks for exactly
    /// its repository and head, also while the first full scan is still under way (`state=current` with no complete
    /// reconciliation yet), and leaves the source's scan state alone. The clock is the database's own; nothing sleeps.
    #[laravel::test(app = testing)]
    async fn a_publication_hint_refreshes_its_head_while_the_first_scan_is_incomplete() {
        use orbit_hub_core::db::actions::{self as store, Cursor, Discovery, Progress};
        use orbit_hub_projects::github::actions::observe::ORBIT;
        use orbit_proto::instance_check::Commit;

        const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";
        const OTHER: &str = "89abcdef0123456789abcdef0123456789abcdef";
        let now = chrono::DateTime::from_timestamp(1_797_465_600, 0).unwrap();
        // Startup: the scan read some pages and has not completed a reconciliation.
        store::add_source(ORBIT.repository_id, ORBIT.installation_id, now)
            .await
            .unwrap();
        let cursor = Cursor {
            since: now - chrono::TimeDelta::hours(24),
            page: 4,
            total: 900,
            newest_run: 77,
        };
        let progress = Progress {
            reconciled_at: None,
            discovery: Discovery::At(cursor),
        };
        store::record(ORBIT.repository_id, &[], &progress, now)
            .await
            .unwrap();
        let before = store::source(ORBIT.repository_id).await.unwrap().unwrap();
        assert_eq!(before.state, store::SourceState::Current);
        assert_eq!(before.last_reconciled_at, None);

        let hook = laravel::resolve::<dyn TaskPublicationHook>().await.unwrap();
        let observer = laravel::resolve::<ActionsObserver>().await.unwrap();
        let published = |repository_id, head: &str| TaskPublished {
            task: 145,
            repository_id,
            pull_request: 312,
            head: Commit::parse(head).unwrap(),
        };
        hook.published(published(ORBIT.repository_id, HEAD));

        assert!(observer.wants(ORBIT.repository_id, HEAD));
        assert!(!observer.wants(ORBIT.repository_id, OTHER));
        // A repository the Hub does not observe is ignored.
        hook.published(published(42, OTHER));
        assert!(!observer.wants(42, OTHER));
        // The hint changed nothing the full scan owns.
        assert_eq!(
            store::source(ORBIT.repository_id).await.unwrap().unwrap(),
            before
        );
    }

    #[test]
    fn hub_log_channels_exclude_nats_wire_traces() {
        let app = configure(
            "127.0.0.1:8080",
            Env::from_iter([
                ("LOG_LEVEL", "trace"),
                ("LOG_CHANNEL", "stderr"),
                ("LOG_STDERR_LEVEL", "trace"),
            ]),
            ConnectionConfig::new("sqlite::memory:"),
        )
        .create();
        let logging = &app.config().logging;
        assert!(
            logging
                .level
                .as_str()
                .ends_with("async_nats::connection=off")
        );
        assert_eq!(
            logging.channels[0].level.as_ref().unwrap().as_str(),
            "trace,async_nats::connection=off"
        );
    }

    #[test]
    fn the_hub_needs_a_valid_app_key() {
        let app = |env: Vec<(&str, &str)>| {
            configure(
                "127.0.0.1:8080",
                Env::from_iter(env),
                ConnectionConfig::new("sqlite::memory:"),
            )
            .create()
        };
        let checked = |app: Application| laravel::testing::__run(app.scope(async || check_key()));
        assert!(checked(app(vec![])).is_err());
        assert!(checked(app(vec![("APP_KEY", "base64:dG9vIHNob3J0")])).is_err());
        let key = laravel::crypt::Encrypter::generate_key(laravel::crypt::Cipher::Aes256Cbc);
        assert!(checked(app(vec![("APP_KEY", &key)])).is_ok());
    }

    /// Laravel reads `lang/*.json` under its base path when it builds an application. A Hub command takes none from
    /// the folder it runs in, and still opens a relative `ORBIT_DB` there. Runs again as a child process, whose
    /// working directory is a project of its own.
    #[test]
    fn a_command_takes_only_its_database_from_the_working_directory() {
        const CHILD: &str = "ORBIT_TEST_WORKING_DIRECTORY_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let app = tool("hub.db", WireGuardNetwork::testing());
            laravel::testing::__run(app.scope(async || migrate().await.unwrap()));
            drop(app);
            offline_tool(std::path::Path::new("hub.db"), true);
            return;
        }
        let project = tempfile::tempdir().unwrap();
        std::fs::create_dir(project.path().join("lang")).unwrap();
        // Not a translation file: an application that reads it does not start.
        std::fs::write(project.path().join("lang/en.json"), "[]").unwrap();
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "app::tests::a_command_takes_only_its_database_from_the_working_directory",
            ])
            .current_dir(project.path())
            .env(CHILD, "1")
            .output()
            .unwrap();
        let output = String::from_utf8_lossy(&child.stdout);
        assert!(child.status.success(), "{output}");
        assert!(output.contains("1 passed"), "{output}");
        assert!(project.path().join("hub.db").is_file());
    }

    #[test]
    fn the_hub_database_is_wal_and_migrates_once() {
        let dir = std::env::temp_dir().join(format!("orbit-hub-wal-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("hub.db");
        let app = configure(
            "127.0.0.1:8080",
            Env::from_iter([(
                "APP_KEY",
                laravel::crypt::Encrypter::generate_key(laravel::crypt::Cipher::Aes256Cbc),
            )]),
            sqlite(path.to_str().unwrap()),
        )
        .create();
        laravel::testing::__run(app.scope(async || {
            migrate().await.unwrap();
            migrate().await.unwrap();
            let ran: i64 = crate::db::sql("SELECT COUNT(*) FROM migrations")
                .unwrap()
                .scalar()
                .await
                .unwrap()
                .unwrap();
            // Each registered core or extension migration ran once.
            assert_eq!(ran, migrations().by_name().len() as i64);
            crate::db::ping().await.unwrap();
        }));
        // SQLite header bytes 18 and 19 are 2 in WAL mode.
        let header = std::fs::read(&path).unwrap();
        assert_eq!(&header[18..20], &[2, 2]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Under SQLite's `BEGIN IMMEDIATE`, a Hub transaction waits out another process's write lock within the busy
    /// timeout, concurrent Hub transactions serialize without losing an update, and a failed one rolls back.
    #[test]
    fn transactions_wait_out_another_writer_serialize_and_roll_back() {
        use orbit_hub_core::db::{sql, transaction};

        async fn bump() -> laravel::Result<()> {
            transaction(async |_| {
                let n: i64 = sql("SELECT n FROM counter")?
                    .scalar()
                    .await?
                    .unwrap_or_default();
                tokio::task::yield_now().await;
                sql("UPDATE counter SET n = ?1")?
                    .bind(n + 1)
                    .statement()
                    .await?;
                Ok(())
            })
            .await
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub.db");
        let app = configure(
            "127.0.0.1:8080",
            Env::from_iter([(
                "APP_KEY",
                laravel::crypt::Encrypter::generate_key(laravel::crypt::Cipher::Aes256Cbc),
            )]),
            sqlite(path.to_str().unwrap()),
        )
        .create();
        laravel::testing::__run(app.scope(async || {
            sql("CREATE TABLE counter (n INTEGER NOT NULL)")
                .unwrap()
                .statement()
                .await
                .unwrap();
            sql("INSERT INTO counter (n) VALUES (0)")
                .unwrap()
                .statement()
                .await
                .unwrap();

            // Another connection holds the write lock for a moment, as the backup's own connection may.
            let other = rusqlite::Connection::open(&path).unwrap();
            other
                .execute_batch("BEGIN IMMEDIATE; UPDATE counter SET n = n + 100;")
                .unwrap();
            let started = std::time::Instant::now();
            let release = std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(300));
                other.execute_batch("COMMIT").unwrap();
            });
            futures::future::try_join_all((0..8).map(|_| bump()))
                .await
                .unwrap();
            assert!(started.elapsed() >= std::time::Duration::from_millis(250));
            release.join().unwrap();

            let failed = transaction(async |_| {
                sql("UPDATE counter SET n = -1")?.statement().await?;
                Err::<(), _>(laravel::Error::msg("abort"))
            })
            .await;
            assert!(failed.is_err());
            let n: i64 = sql("SELECT n FROM counter")
                .unwrap()
                .scalar()
                .await
                .unwrap()
                .unwrap();
            assert_eq!(n, 108);
        }));
    }

    /// The schema as SQLite reports it: each column with its type, `NOT NULL`, default and key, each foreign key, and
    /// each index, trigger and view with its SQL.
    async fn schema() -> String {
        crate::db::sql(
            "SELECT group_concat(line, char(10)) FROM (
                SELECT m.name || '.' || p.name || ' ' || p.type || ' ' || p.\"notnull\" || ' '
                    || ifnull(p.dflt_value, '-') || ' ' || p.pk AS line
                FROM sqlite_master m, pragma_table_xinfo(m.name) p
                WHERE m.type = 'table' AND m.name <> 'migrations'
                UNION ALL
                SELECT m.name || ' fk ' || f.\"from\" || ' -> ' || f.\"table\" || '.' || ifnull(f.\"to\", '-') || ' '
                    || f.on_update || ' ' || f.on_delete
                FROM sqlite_master m, pragma_foreign_key_list(m.name) f
                WHERE m.type = 'table'
                UNION ALL
                SELECT type || ' ' || name || ' ' || ifnull(sql, '-') FROM sqlite_master
                WHERE type IN ('index', 'trigger', 'view')
                ORDER BY 1
            )",
        )
        .unwrap()
        .scalar()
        .await
        .unwrap()
        .unwrap()
    }

    /// The earlier migration chain's names, as the schema migration lists them.
    fn earlier() -> Vec<&'static str> {
        let source = include_str!("../../hub-core/database/migrations/2026_12_07_000000_schema.rs");
        let list = source
            .split("const EARLIER: &[&str] = &[")
            .nth(1)
            .and_then(|rest| rest.split("];").next())
            .unwrap();
        list.split('"').skip(1).step_by(2).collect()
    }

    /// The record event triggers the earlier chain made, each on the table it watched.
    const RECORD_TRIGGERS: &[(&str, &str)] = &[
        ("record_activity_created", "AFTER INSERT ON activities"),
        ("record_instance_created", "AFTER INSERT ON instances"),
        ("record_instance_deleted", "AFTER DELETE ON instances"),
        ("record_instance_updated", "AFTER UPDATE ON instances"),
        ("record_node_created", "AFTER INSERT ON nodes"),
        ("record_node_deleted", "AFTER DELETE ON nodes"),
        ("record_node_role_added", "AFTER INSERT ON node_roles"),
        ("record_node_role_changed", "AFTER UPDATE ON node_roles"),
        ("record_node_role_removed", "AFTER DELETE ON node_roles"),
        ("record_node_updated", "AFTER UPDATE ON nodes"),
        ("record_operation_created", "AFTER INSERT ON operations"),
        (
            "record_operation_progress_added",
            "AFTER INSERT ON operation_progress",
        ),
        (
            "record_operation_progress_changed",
            "AFTER UPDATE ON operation_progress",
        ),
        ("record_operation_updated", "AFTER UPDATE ON operations"),
        ("record_process_created", "AFTER INSERT ON processes"),
        ("record_process_deleted", "AFTER DELETE ON processes"),
        ("record_process_updated", "AFTER UPDATE ON processes"),
        ("record_route_created", "AFTER INSERT ON routes"),
        ("record_route_deleted", "AFTER DELETE ON routes"),
        ("record_route_updated", "AFTER UPDATE ON routes"),
    ];

    async fn remove_access_schema() {
        for statement in [
            "DROP TABLE node_access",
            "DROP INDEX nodes_wireguard_ip",
            "ALTER TABLE nodes DROP COLUMN wireguard_ip",
            "ALTER TABLE nodes DROP COLUMN agent",
        ] {
            crate::db::sql(statement)
                .unwrap()
                .statement()
                .await
                .unwrap();
        }
    }

    /// As the earlier chain left a database: its extra columns (dev-server bookkeeping too), its record event outbox and
    /// triggers, its tables for running Operations' secrets and plans and for Caddy adoptions and backups, no Fleet Root CA tables,
    /// and its migration records in place of the schema's.
    ///
    /// It runs the schema migration alone and undoes what that one changed on adoption. No later migration has run, so
    /// a new table or column needs no line here, as it would if this ran every migration and dropped what they added.
    async fn as_the_earlier_chain_left_it(names: &[&str]) {
        let all = migrations();
        let schema_alone = laravel::db::Migrations::__new(
            0,
            false,
            vec![*all.by_name()["2026_12_07_000000_schema"]],
        );
        laravel_database::db::migrations::Migrator {
            connection: laravel::db::default_connection().unwrap(),
            migrations: &schema_alone,
        }
        .migrate(|_| {})
        .await
        .unwrap();
        remove_access_schema().await;
        let mut statements = vec![
            "ALTER TABLE nodes ADD COLUMN settings_backfilled INTEGER NOT NULL DEFAULT 0".to_owned(),
            "ALTER TABLE nodes ADD COLUMN last_seen TEXT".to_owned(),
            "ALTER TABLE routes ADD COLUMN published_vite TEXT".to_owned(),
            "ALTER TABLE routes ADD COLUMN published_vite_known INTEGER NOT NULL DEFAULT 0".to_owned(),
            "ALTER TABLE processes ADD COLUMN rendered_projection TEXT".to_owned(),
            "ALTER TABLE database_connections ADD COLUMN create_attempt TEXT".to_owned(),
            "ALTER TABLE database_connections ADD COLUMN owner_adopted INTEGER NOT NULL DEFAULT 0".to_owned(),
            "ALTER TABLE database_servers ADD COLUMN default_open INTEGER NOT NULL DEFAULT 0".to_owned(),
            "CREATE TABLE record_events (id INTEGER PRIMARY KEY AUTOINCREMENT, type TEXT NOT NULL,
                record_id TEXT NOT NULL, snapshot TEXT, created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')))"
                .to_owned(),
            "CREATE TABLE operation_secrets (operation TEXT PRIMARY KEY REFERENCES operations (id) ON DELETE CASCADE,
                payload TEXT NOT NULL)"
                .to_owned(),
            "CREATE TABLE operation_plans (operation TEXT PRIMARY KEY REFERENCES operations (id) ON DELETE CASCADE,
                plan TEXT NOT NULL)"
                .to_owned(),
            "CREATE TABLE caddy_adoptions (node TEXT PRIMARY KEY REFERENCES nodes (name) ON DELETE CASCADE,
                status TEXT NOT NULL)"
                .to_owned(),
            "CREATE TABLE IF NOT EXISTS caddy_backups (
                id INTEGER PRIMARY KEY,
                node TEXT NOT NULL REFERENCES nodes (name) ON DELETE CASCADE,
                backup TEXT NOT NULL,
                path TEXT NOT NULL,
                caddyfile TEXT NOT NULL,
                sha256 TEXT NOT NULL,
                created_at TEXT NOT NULL,
                restored_at TEXT,
                UNIQUE (node, backup)
            )"
            .to_owned(),
            "ALTER TABLE websocket_nodes ADD COLUMN certificate TEXT NOT NULL DEFAULT ''".to_owned(),
            "DROP TABLE fleet_ca".to_owned(),
            "DROP TABLE node_pki".to_owned(),
            "ALTER TABLE tools DROP COLUMN confirmed_intent".to_owned(),
            "ALTER TABLE vpn DROP COLUMN dns_applied".to_owned(),
            "DROP TABLE gateway_releases".to_owned(),
            "DROP TABLE gateway_release_automation".to_owned(),
            "DELETE FROM migrations".to_owned(),
        ];
        for (name, on) in RECORD_TRIGGERS {
            statements.push(format!(
                "CREATE TRIGGER {name} {on} BEGIN
                    INSERT INTO record_events (type, record_id) VALUES ('{name}', '');
                 END"
            ));
        }
        for statement in statements {
            let statement: &'static str = Box::leak(statement.into_boxed_str());
            crate::db::sql(statement)
                .unwrap()
                .statement()
                .await
                .unwrap();
        }
        for name in names {
            crate::db::sql("INSERT INTO migrations (migration, batch) VALUES (?1, 1)")
                .unwrap()
                .bind(*name)
                .statement()
                .await
                .unwrap();
        }
    }

    fn scratch(name: &str) -> (std::path::PathBuf, Application) {
        let dir = std::env::temp_dir().join(format!("orbit-hub-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let app = configure(
            "127.0.0.1:8080",
            Env::from_iter([(
                "APP_KEY",
                laravel::crypt::Encrypter::generate_key(laravel::crypt::Cipher::Aes256Cbc),
            )]),
            sqlite(dir.join("hub.db").to_str().unwrap()),
        )
        .create();
        (dir, app)
    }

    /// Nodes that run an agent without the core agent Tool get it, once.
    #[test]
    fn enrolled_nodes_without_the_agent_tool_get_it() {
        const BACKFILL: &str = "2026_12_13_000000_agent_tools_for_enrolled_nodes";
        let (dir, app) = scratch("agent-tool-backfill");
        laravel::testing::__run(app.scope(async || {
            migrate().await.unwrap();
            crate::db::insert_node("linux", "10.0.0.1", &[], chrono::Utc::now())
                .await
                .unwrap();
            orbit_hub_core::testing::before_node_ids().await;
            for statement in [
                "INSERT INTO nodes (name, host, platform, agent, created_at) VALUES ('mac', '10.44.0.6', 'macos', 1, '2026-12-01T00:00:00Z')",
                "INSERT INTO nodes (name, host, platform, agent, created_at) VALUES ('ipad', '10.44.0.7', 'ipados', 0, '2026-12-01T00:00:00Z')",
            ] {
                crate::db::sql(statement).unwrap().statement().await.unwrap();
            }
            let agent_tools = async || -> Vec<String> {
                crate::db::sql(
                    "SELECT node || ' ' || status || ' ' || owned FROM tools
                     WHERE manager IN ('agent', 'orbit') AND package = 'orbit-agent' ORDER BY node",
                )
                .unwrap()
                .select()
                .await
                .unwrap()
                .iter()
                .map(|r| r.try_get(0).unwrap())
                .collect()
            };
            assert_eq!(agent_tools().await, ["linux installed 1"]);
            for _ in 0..2 {
                crate::db::sql("DELETE FROM migrations WHERE migration = ?1")
                    .unwrap()
                    .bind(BACKFILL)
                    .statement()
                    .await
                    .unwrap();
                migrate().await.unwrap();
                // The backfill names nodes, as the database did when it came.
                orbit_hub_core::testing::before_node_ids().await;
                assert_eq!(
                    agent_tools().await,
                    ["linux installed 1", "mac installed 1"]
                );
            }
            migrate().await.unwrap();
            let mac = crate::db::tools::find("mac", "agent", "orbit-agent")
                .await
                .unwrap()
                .unwrap();
            assert!(mac.is_core());
        }));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Existing `('agent', 'orbit-agent')` rows migrate cleanly in place to `('orbit', 'orbit-agent')`,
    /// deduplicating idempotently if an `('orbit', 'orbit-agent')` row already exists.
    #[test]
    fn agent_tool_manager_migrates_to_orbit_idempotently() {
        const MIGRATION: &str = "2026_12_23_120000_migrate_agent_tool_manager_to_orbit";
        let (dir, app) = scratch("orbit-manager-migration");
        laravel::testing::__run(app.scope(async || {
            migrate().await.unwrap();
            crate::db::insert_node("legacy-node", "10.0.0.10", &[], chrono::Utc::now())
                .await
                .unwrap();
            crate::db::insert_node("both-node", "10.0.0.11", &[], chrono::Utc::now())
                .await
                .unwrap();
            orbit_hub_core::testing::before_node_ids().await;
            // Simulate legacy-node having only an old `agent` row and both-node having both rows.
            crate::db::sql(
                "UPDATE tools SET manager = 'agent', desired_version = 'v1'
                 WHERE node = 'legacy-node' AND manager = 'orbit' AND package = 'orbit-agent'",
            )
            .unwrap()
            .statement()
            .await
            .unwrap();
            let legacy_id: i64 = crate::db::sql(
                "SELECT id FROM tools WHERE node = 'legacy-node' AND manager = 'agent' AND package = 'orbit-agent'",
            )
            .unwrap()
            .scalar()
            .await
            .unwrap()
            .unwrap();
            crate::db::sql(
                "INSERT INTO tools (node, manager, package, status, owned, created_at, updated_at)
                 VALUES ('both-node', 'agent', 'orbit-agent', 'installed', 1, '2026-12-01T00:00:00Z', '2026-12-01T00:00:00Z')",
            )
            .unwrap()
            .statement()
            .await
            .unwrap();
            let both_orbit_id: i64 = crate::db::sql(
                "SELECT id FROM tools WHERE node = 'both-node' AND manager = 'orbit' AND package = 'orbit-agent'",
            )
            .unwrap()
            .scalar()
            .await
            .unwrap()
            .unwrap();

            for again in [false, true] {
                if again {
                    orbit_hub_core::testing::before_node_ids().await;
                }
                crate::db::sql("DELETE FROM migrations WHERE migration = ?1")
                    .unwrap()
                    .bind(MIGRATION)
                    .statement()
                    .await
                    .unwrap();
                migrate().await.unwrap();
            }

            let migrated = crate::db::tools::find("legacy-node", "orbit", "orbit-agent")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(migrated.id, legacy_id);
            assert_eq!(migrated.desired_version.as_deref(), Some("v1"));
            assert!(migrated.is_core());
            assert!(
                crate::db::tools::find("legacy-node", "agent", "orbit-agent")
                    .await
                    .unwrap()
                    .is_none()
            );

            let kept = crate::db::tools::find("both-node", "orbit", "orbit-agent")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(kept.id, both_orbit_id);
            assert!(
                crate::db::tools::find("both-node", "agent", "orbit-agent")
                    .await
                    .unwrap()
                    .is_none()
            );
        }));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Whatever already claims `hub.orbit` stops the release that takes the name, and is named: nothing is migrated then.
    /// The serving host may be called `hub`, and an OAuth flow from before keeps the callback it started with.
    #[test]
    fn a_claimed_hub_name_stops_the_migration() {
        const MIGRATION: &str = "2026_12_25_180000_hub_private_name";
        let (dir, app) = scratch("hub-name");
        let run = async |statement: &'static str| {
            crate::db::sql(statement)
                .unwrap()
                .statement()
                .await
                .unwrap();
        };
        laravel::testing::__run(app.scope(async || {
            migrate().await.unwrap();
            orbit_hub_core::testing::before_node_ids().await;
            run("ALTER TABLE github_oauth_states DROP COLUMN redirect_uri").await;
            crate::db::sql("DELETE FROM migrations WHERE migration = ?1")
                .unwrap()
                .bind(MIGRATION)
                .statement()
                .await
                .unwrap();
            run("INSERT INTO nodes (name, host, platform, agent, created_at) VALUES
                 ('hub', '10.44.0.6', 'linux', 1, '2026-12-01T00:00:00Z'),
                 ('web', '10.44.0.7', 'linux', 1, '2026-12-01T00:00:00Z')")
            .await;
            run("INSERT INTO routes (domain, publication, node, status, created_at, updated_at) VALUES
                 ('hub.orbit', 'private', 'web', 'active', 't', 't'),
                 ('hub.example.com', 'private', 'web', 'active', 't', 't')")
            .await;
            run("INSERT INTO private_dns_records (kind, name, address) VALUES
                 ('record', 'hub.orbit', '10.44.0.9'), ('record', 'docs.orbit', '10.44.0.9')")
            .await;
            run("INSERT INTO github_oauth_states (state_hash, profile_id, caller_node, pkce_verifier, expires_at)
                 VALUES ('h', 0, 'web', 'v', '2999-01-01 00:00:00+00:00')")
            .await;
            let error = migrate().await.unwrap_err().to_string();
            assert!(
                error.contains("node hub, Route hub.orbit, private DNS record hub.orbit already"),
                "{error}"
            );
            for resolved in [
                "DELETE FROM nodes WHERE name = 'hub'",
                "DELETE FROM routes WHERE domain = 'hub.orbit'",
                "DELETE FROM private_dns_records WHERE name = 'hub.orbit'",
            ] {
                assert!(migrate().await.is_err(), "{resolved}");
                run(resolved).await;
            }
            migrate().await.unwrap();
            let redirect = crate::db::sql("SELECT redirect_uri IS NULL FROM github_oauth_states")
                .unwrap()
                .scalar::<i64>()
                .await
                .unwrap();
            assert_eq!(redirect, Some(1));
        }));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A database every earlier migration ran on is taken as the schema: it keeps its rows, loses the columns and
    /// tables nothing reads (the heartbeat column `last_seen` and the dev-server bookkeeping too), and records only the
    /// schema migration.
    #[test]
    fn a_database_the_earlier_chain_built_is_adopted() {
        let fresh = fresh_schema("adopt-fresh");
        let (dir, app) = scratch("adopt");
        laravel::testing::__run(app.scope(async || {
            let names = earlier();
            assert_eq!(names.len(), 40);
            as_the_earlier_chain_left_it(&names).await;
            crate::db::sql(
                "INSERT INTO nodes (name, host, created_at, version, last_seen) VALUES ('n1', '10.0.0.1', 't', 'v', 't')",
            )
            .unwrap()
            .statement()
            .await
            .unwrap();
            crate::db::sql(
                "INSERT INTO caddy_backups (node, backup, path, caddyfile, sha256, created_at)
                 VALUES ('n1', 'backup', '/etc/caddy/Caddyfile', 'fixture', 'fixture', 't')",
            )
            .unwrap()
            .statement()
            .await
            .unwrap();
            crate::db::sql(
                "INSERT INTO capacity_reservations (operation_id, node, instance_id, ram, pool, created_at)
                 VALUES ('op-legacy', 'n1', 7, 1024, 2048, 't')",
            )
            .unwrap()
            .statement()
            .await
            .unwrap();
            assert_ne!(schema().await, fresh);

            migrate().await.unwrap();
            let adopted = schema().await;
            assert!(!adopted.contains("caddy_backups"));
            assert_eq!(adopted, fresh);
            let preserved = crate::db::capacity::of_node("op-legacy", "n1")
                .await
                .unwrap();
            assert_eq!(
                preserved,
                Some(crate::db::capacity::Held {
                    ram: 1024,
                    pool: 2048,
                })
            );
            let ran: Vec<String> = crate::db::sql("SELECT migration FROM migrations ORDER BY migration")
                .unwrap()
                .select()
                .await
                .unwrap()
                .iter()
                .map(|r| r.try_get(0).unwrap())
                .collect();
            let registered: Vec<_> = migrations().by_name().into_keys().collect();
            assert_eq!(ran, registered);
            let nodes: i64 = crate::db::sql("SELECT COUNT(*) FROM nodes")
                .unwrap()
                .scalar()
                .await
                .unwrap()
                .unwrap();
            assert_eq!(nodes, 1);

            // Verify the upgraded triggers guard `instances.worker_node` as well as `instances.node`.
            for name in ["n2", "n3"] {
                crate::db::insert_node(name, "10.0.0.2", &[], chrono::Utc::now())
                    .await
                    .unwrap();
            }
            crate::db::sql(
                "INSERT INTO projects (id, name, slug, code, type, source_access, created_at, updated_at)
                 VALUES (1, 'Shop', 'shop', 'SHP', 'laravel-app', 'none', 't', 't')",
            )
            .unwrap()
            .statement()
            .await
            .unwrap();
            crate::db::sql(
                "INSERT INTO instances (id, project_id, node, worker_node, name, status, kind, created_at, updated_at)
                 VALUES (10, 1, (SELECT id FROM nodes WHERE name = 'n1'), (SELECT id FROM nodes WHERE name = 'n2'), 'production', 'active', 'production', 't', 't')",
            )
            .unwrap()
            .statement()
            .await
            .unwrap();
            let delete_worker = crate::db::sql("DELETE FROM nodes WHERE name = 'n2'")
                .unwrap()
                .statement()
                .await;
            assert!(
                delete_worker
                    .unwrap_err()
                    .to_string()
                    .contains("node.has_instances")
            );
            crate::db::sql("INSERT INTO node_removals (node, created_at)
                 VALUES ((SELECT id FROM nodes WHERE name = 'n3'), 't')")
                .unwrap()
                .statement()
                .await
                .unwrap();
            let insert_removing_worker = crate::db::sql(
                "INSERT INTO instances (id, project_id, node, worker_node, name, status, kind, created_at, updated_at)
                 VALUES (11, 1, (SELECT id FROM nodes WHERE name = 'n1'), (SELECT id FROM nodes WHERE name = 'n3'), 'staging', 'active', 'production', 't', 't')",
            )
            .unwrap()
            .statement()
            .await;
            assert!(
                insert_removing_worker
                    .unwrap_err()
                    .to_string()
                    .contains("node.removing")
            );
            let update_removing_worker =
                crate::db::sql("UPDATE instances SET worker_node = (SELECT id FROM nodes WHERE name = 'n3') WHERE id = 10")
                    .unwrap()
                    .statement()
                    .await;
            assert!(
                update_removing_worker
                    .unwrap_err()
                    .to_string()
                    .contains("node.removing")
            );
        }));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Tasks takes over Tasks' pull request vetoes, shared repairs and first CI results: a database whose Tasks
    /// recorded them gets each row in `task_pull_state`, `task_main_repairs` and `task_first_ci` once, however often the
    /// copy runs, and keeps Tasks tables as they were. A database without Tasks tables migrates with empty Tasks tables.
    #[test]
    fn a_database_the_earlier_chain_built_is_adopted_with_tasks_merge_state() {
        const COPY: &str = "2026_12_18_970000_create_task_merge_state";
        const PULLS: &str =
            "project_id, pull_request, failed_sha, failed_check, failed_check_id, failed_run_id,
            failed_at, dequeued_sha, dequeued_reason, dequeued_group_sha, dequeued_at, open";
        const REPAIRS: &str = "id, project_id, base_branch, base_sha, check_name, task_id, created_at, finished_at, resolved_base_sha";
        const FIRST_CI: &str =
            "task_id, project_id, pull_request, head_sha, outcome, first_check, recorded_at";
        let (dir, app) = scratch("adopt-merge-state");
        laravel::testing::__run(app.scope(async || {
            let run = async |statement: &str| {
                let statement: &'static str = Box::leak(statement.to_owned().into_boxed_str());
                crate::db::sql(statement).unwrap().statement().await.unwrap();
            };
            let count = async |query: &str| -> i64 {
                let query: &'static str = Box::leak(query.to_owned().into_boxed_str());
                crate::db::sql(query).unwrap().scalar().await.unwrap().unwrap()
            };
            migrate_to_former_names().await.unwrap();
            let former = schema().await;
            run("INSERT INTO projects (id, name, slug, code, type, source_access, created_at, updated_at)
                 VALUES (1, 'Shop', 'shop', 'SHP', 'laravel-app', 'none', 't', 't')")
            .await;
            // As the database stood before Tasks owned the merge state, with what Tasks recorded.
            // The migration that adds to these tables comes after them, so it had not run either.
            run("DROP TABLE task_ci_retries").await;
            run("DELETE FROM migrations WHERE migration = '2026_12_27_950000_create_task_ci_retries'")
                .await;
            run("DROP TABLE task_first_ci").await;
            run("DROP TABLE task_main_repairs").await;
            run("DROP TABLE task_pull_state").await;
            run(&format!("DELETE FROM migrations WHERE migration = '{COPY}'")).await;
            run(&format!(
                "INSERT INTO factory_pull_state ({PULLS}) VALUES
                    (1, 5, '{a}', 'lint', 7, 9, 't1', NULL, NULL, NULL, NULL, 1),
                    (1, 6, NULL, NULL, NULL, NULL, NULL, '{b}', 'MANUAL', '{c}', 't2', 0)",
                a = "a".repeat(40),
                b = "b".repeat(40),
                c = "c".repeat(40),
            ))
            .await;
            run(&format!(
                "INSERT INTO factory_main_repairs ({REPAIRS}) VALUES
                    (3, 1, 'main', '{e}', 'lint', 41, 't2b', NULL, NULL),
                    (4, 1, 'main', '{e}', 'test', 42, 't4', 't5', '{f}')",
                e = "e".repeat(40),
                f = "f".repeat(40),
            ))
            .await;
            run(&format!(
                "INSERT INTO factory_first_ci ({FIRST_CI}) VALUES
                    (41, 1, 5, '{a}', 'failed', 'lint', 't6'),
                    (42, 1, 6, '{b}', 'passed', NULL, 't7')",
                a = "a".repeat(40),
                b = "b".repeat(40),
            ))
            .await;

            // The copy runs at switchover, and changes nothing when it runs again.
            for _ in 0..2 {
                run(&format!("DELETE FROM migrations WHERE migration = '{COPY}'")).await;
                migrate().await.unwrap();
                assert_eq!(schema().await, former);
                for (tasks, factory, columns, rows) in [
                    ("task_pull_state", "factory_pull_state", PULLS, 2),
                    ("task_main_repairs", "factory_main_repairs", REPAIRS, 2),
                    ("task_first_ci", "factory_first_ci", FIRST_CI, 2),
                ] {
                    assert_eq!(count(&format!("SELECT COUNT(*) FROM {tasks}")).await, rows);
                    assert_eq!(count(&format!("SELECT COUNT(*) FROM {factory}")).await, rows);
                    let differing = format!(
                        "SELECT COUNT(*) FROM (SELECT {columns} FROM {tasks} EXCEPT SELECT {columns} FROM {factory})"
                    );
                    assert_eq!(count(&differing).await, 0, "{tasks} holds what {factory} held");
                }
            }
            // A new repair numbers after the copied ones.
            run(&format!(
                "INSERT INTO task_main_repairs (project_id, base_branch, base_sha, check_name, task_id, created_at)
                 VALUES (1, 'main', '{e}', 'build', 43, 't6')",
                e = "e".repeat(40),
            ))
            .await;
            assert_eq!(count("SELECT MAX(id) FROM task_main_repairs").await, 5);

            // Without Tasks tables the migration still creates the Tasks tables, empty.
            for table in [
                "task_first_ci",
                "task_main_repairs",
                "task_pull_state",
                "factory_first_ci",
                "factory_main_repairs",
                "factory_pull_state",
            ] {
                run(&format!("DROP TABLE {table}")).await;
            }
            run(&format!("DELETE FROM migrations WHERE migration = '{COPY}'")).await;
            migrate().await.unwrap();
            assert_eq!(count("SELECT COUNT(*) FROM task_pull_state").await, 0);
            assert_eq!(count("SELECT COUNT(*) FROM task_main_repairs").await, 0);
            assert_eq!(count("SELECT COUNT(*) FROM task_first_ci").await, 0);
        }));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Tasks owns `auto_merge` and `maintenance` once the `factory` switch is gone: a Hub that ran Tasks with
    /// Tasks off, and so neither policy, has both off after the upgrade; one with Tasks on keeps them. Neither keeps
    /// the switch or loses anything else.
    #[test]
    fn tasks_disabled_policy_preserved_on_tasks_fold() {
        let (dir, app) = scratch("factory-fold");
        laravel::testing::__run(app.scope(async || {
            let run = async |statement: &'static str| {
                crate::db::sql(statement).unwrap().statement().await.unwrap();
            };
            let read = async |query: &'static str| -> Vec<String> {
                crate::db::sql(query)
                    .unwrap()
                    .select()
                    .await
                    .unwrap()
                    .iter()
                    .map(|row| row.try_get(0).unwrap())
                    .collect()
            };
            migrate_to_former_names().await.unwrap();
            run("INSERT INTO nodes (name, host, created_at) VALUES ('build', '10.0.0.1', 't')").await;
            run("INSERT INTO projects (id, name, slug, code, type, source_access, created_at, updated_at) VALUES
                    (1, 'Shop', 'shop', 'SHP', 'laravel-app', 'none', 't', 't'),
                    (2, 'Blog', 'blog', 'BLG', 'laravel-app', 'none', 't', 't')")
            .await;
            run("INSERT INTO factory_ci_places (node, place, project_id, repository, runner)
                 VALUES ('build', 1, 1, 'acme/shop', 'orbit-ci-1')")
            .await;
            run("INSERT INTO factory_project_settings (project_id, auto_merge, maintenance)
                 VALUES (1, 'off', 'off'), (2, 'off', 'off')")
            .await;

            for (factory, expected) in [
                (false, ["1 off off", "2 off off"]),
                (true, ["1 on on", "2 off on"]),
            ] {
                // As the earlier release left the database.
                run("DELETE FROM migrations WHERE migration = '2026_12_24_960000_fold_factory_switch'").await;
                run("DELETE FROM extension_switches").await;
                run("INSERT INTO extension_switches (slug, enabled_at) VALUES ('ai-router', 't'), ('tasks', 't')").await;
                if factory {
                    run("INSERT INTO extension_switches (slug, enabled_at) VALUES ('factory', 't')").await;
                }
                run("UPDATE factory_project_settings SET auto_merge = iif(project_id = 1, 'on', 'off'), maintenance = 'on'")
                    .await;

                migrate().await.unwrap();
                assert_eq!(
                    read("SELECT project_id || ' ' || auto_merge || ' ' || maintenance FROM factory_project_settings
                          ORDER BY project_id")
                    .await,
                    expected,
                    "factory enabled: {factory}"
                );
                assert_eq!(
                    read("SELECT slug FROM extension_switches ORDER BY slug").await,
                    ["ai-router", "tasks"]
                );
                assert_eq!(read("SELECT runner FROM factory_ci_places").await, ["orbit-ci-1"]);
            }
        }));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn startup_scrubs_preexisting_audit_rows_once() {
        let (dir, app) = scratch("audit-scrub");
        laravel::testing::__run(app.scope(async || {
            use crate::db::{self, activities};
            migrate().await.unwrap();
            db::sql("PRAGMA user_version = 0").unwrap().statement().await.unwrap();
            for (command, properties, message) in [
                ("database:query", r#"{"input":{"sql":"SELECT 'fixture-query'"},"query":{"sql":"fixture-query"}}"#, "query failed: SELECT 'fixture-query'"),
                ("env:update", r#"{"input":{"value":"fixture-env"}}"#, "invalid fixture-env"),
                ("process:create", r#"{"input":{"name":"worker","command":["echo","fixture-arg"],"custom":{"spec":"fixture-nested"}}}"#, "command failed: fixture-arg"),
                ("unknown:command", "{invalid fixture-json", "invalid fixture-input"),
            ] {
                db::sql("INSERT INTO activities (request_id, command, method, path, status, message, properties, created_at)
                         VALUES ('older', ?1, 'POST', '/api/v1/test', 'failed', ?2, ?3, '2026-12-08T00:00:00Z')")
                    .unwrap().bind(command).bind(message).bind(properties).statement().await.unwrap();
            }
            migrate().await.unwrap();
            let rows = activities::list(&activities::Filter::default(), 10).await.unwrap();
            assert_eq!(rows.len(), 4);
            for row in &rows {
                assert!(!serde_json::to_string(row).unwrap().contains("fixture"));
            }
            assert_eq!(rows[1].properties["input"], serde_json::json!({"name": "worker"}));
            assert_eq!(rows[2].properties["input"], serde_json::Value::Null);
            assert_eq!(rows[3].properties["query"], serde_json::json!({}));
            assert_eq!(db::sql("PRAGMA user_version").unwrap().scalar::<i64>().await.unwrap(), Some(1));
            // A second startup does not rewrite the history.
            migrate().await.unwrap();
            let again = activities::list(&activities::Filter::default(), 10).await.unwrap();
            assert_eq!(serde_json::to_value(rows).unwrap(), serde_json::to_value(again).unwrap());
        }));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn core_schema_has_no_caddy_backups() {
        let (dir, app) = scratch("caddy-schema");
        laravel::testing::__run(app.scope(async || {
            migrate().await.unwrap();
            assert!(!schema().await.contains("caddy_backups"));
        }));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn core_schema_has_no_record_event_triggers() {
        let (dir, app) = scratch("event-schema");
        laravel::testing::__run(app.scope(async || {
            migrate().await.unwrap();
            let count = crate::db::sql("SELECT count(*) FROM sqlite_schema WHERE type = 'trigger'
                                      AND (name GLOB 'record_*' OR instr(lower(sql), 'record_events') > 0)")
                .unwrap().scalar::<i64>().await.unwrap();
            assert_eq!(count, Some(0));
        }));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The schema of a database that starts with this release.
    fn fresh_schema(name: &str) -> String {
        let (dir, app) = scratch(name);
        let schema = laravel::testing::__run(app.scope(async || {
            migrate().await.unwrap();
            schema().await
        }));
        std::fs::remove_dir_all(dir).unwrap();
        schema
    }

    /// The former release is the one before a boundary, so a new migration is left out of it by its name, and one that
    /// release had is not.
    #[test]
    fn a_later_migration_is_left_out_of_the_former_release_by_its_name() {
        use laravel::db::{__Migration, __Step, __StepFuture, Migrations, Transaction};

        const LATER: &str = "9999_12_31_000000_later";
        const REQUIRED: &str = "2026_12_28_980000_node_reports";
        fn later<'a>(tx: &'a mut Transaction<'_>) -> __StepFuture<'a> {
            Box::pin(async move {
                let table = "CREATE TABLE later (id INTEGER PRIMARY KEY)";
                tx.query(table).statement().await.map(drop)
            })
        }
        /// The migrations the former release ran, and the schema once `all` upgraded its database.
        fn upgrade(name: &str, all: &Migrations) -> (Vec<String>, String) {
            let (dir, app) = scratch(name);
            let result = laravel::testing::__run(app.scope(async || {
                let run = async || {
                    laravel_database::db::migrations::Migrator {
                        connection: laravel::db::default_connection().unwrap(),
                        migrations: all,
                    }
                    .migrate(|_| {})
                    .await
                    .unwrap();
                };
                leave_out_former(all, &PRESENT_NAMES).await.unwrap();
                run().await;
                let ran = "SELECT migration FROM migrations WHERE batch > 0 ORDER BY migration";
                let ran = crate::db::sql(ran).unwrap().select().await.unwrap();
                let ran = ran.iter().map(|row| row.try_get(0).unwrap()).collect();
                to_present_names().await.unwrap();
                run().await;
                (ran, schema().await)
            }));
            std::fs::remove_dir_all(dir).unwrap();
            result
        }

        let registered = migrations();
        let registered = registered.by_name();
        let set = |keep: &dyn Fn(&str) -> bool| {
            let kept = registered.iter().filter(|(name, _)| keep(name));
            kept.map(|(_, migration)| **migration).collect::<Vec<_>>()
        };
        let former: Vec<_> = registered
            .keys()
            .filter(|name| **name < IDENTITIES && !PRESENT_NAMES.contains(name))
            .copied()
            .collect();
        assert!(former.contains(&REQUIRED));
        let fresh = fresh_schema("boundary-fresh");

        let mut all = set(&|_| true);
        all.push(__Migration::__new(LATER, __Step::Transaction(later)));
        let (ran, upgraded) = upgrade("boundary-later", &Migrations::__new(0, false, all));
        assert_eq!(ran, former);
        let (added, kept): (Vec<_>, Vec<_>) = upgraded
            .lines()
            .partition(|line| line.starts_with("later."));
        assert_eq!(added, ["later.id INTEGER 0 - 1"]);
        assert_eq!(kept.join("\n"), fresh);

        // Without one that the former release had, neither its database nor the upgraded one is right.
        let all = Migrations::__new(0, false, set(&|name| name != REQUIRED));
        let (ran, upgraded) = upgrade("boundary-required", &all);
        assert_ne!(ran, former);
        assert_ne!(upgraded, fresh);
    }

    /// A database the release before the present names left keeps every record under its present name, and ends with
    /// the schema of a fresh one.
    #[test]
    fn an_upgrade_keeps_every_record_under_its_present_name() {
        let fresh = fresh_schema("names-fresh");
        let (dir, app) = scratch("names-upgrade");
        let path = dir.join("hub.db");
        laravel::testing::__run(app.scope(async || {
            use crate::db;
            migrate_to_former_names().await.unwrap();
            let former = rusqlite::Connection::open(&path).unwrap();
            former.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
            former
                .execute_batch(
                    r#"INSERT INTO nodes (name, host, created_at) VALUES ('n1', '10.0.0.1', 't');
                     INSERT INTO projects (id, name, slug, code, type, source_access, created_at, updated_at) VALUES
                        (1, 'Both', 'both', 'BTH', 'generic', 'none', 't', 't'),
                        (2, 'Policy', 'policy', 'PLC', 'generic', 'none', 't', 't'),
                        (3, 'Agents', 'agents', 'AGN', 'generic', 'none', 't', 't');
                     INSERT INTO operations (id, node, kind, params, status, created_at) VALUES
                        ('op-1', 'n1', 'gateway.release', '{}', 'succeeded', 't'),
                        ('op-2', 'n1', 'gateway.release', '{}', 'running', 't'),
                        ('op-3', 'n1', 'node.converge', '{}', 'succeeded', 't');
                     INSERT INTO gateway_releases (id, operation_id, sha, trigger, previous, outcome, created_at, updated_at)
                        VALUES (4, 'op-1', printf('%.40c', 'a'), 'deploy', printf('%.40c', 'b'), 'verified', 't', 't'),
                               (9, 'op-2', printf('%.40c', 'c'), 'deploy', printf('%.40c', 'a'), 'running', 't', 't');
                     UPDATE gateway_release_automation SET enabled = 1, revision = 3, branch_head = 'head';
                     UPDATE gateway_fleet_rollout SET last_rolled_out_gateway_sha = 'hub', last_rolled_out_agent_sha = 'agent',
                        latest = '{"status":"succeeded","gateway_sha":"hub","agent_sha":"agent","nodes":["n1"]}';
                     INSERT INTO ci_scaleset_macos_assignments (operation_id, run_id, node, host_slot, organization,
                        organization_id, installation_id, repository, repository_id, scale_set_name, runner_group_id,
                        workflow_path, git_ref, head_sha, workflow_run_id, run_attempt, job_name, job_id, technician_slot,
                        phase, created_at, updated_at)
                        VALUES ('op-3', 'run', 'n1', 0, 'acme', 1, 2, 'acme/app', 3, 'set', 1, 'ci.yml', 'refs/heads/main',
                            'sha', 4, 1, 'job', 5, 'slot-0', 'quarantined', 't', 't');
                     INSERT INTO github_app_registration (id, state_hash, name, gateway_url, expires_at)
                        VALUES (1, 'h', 'App', 'https://hub.example.com', 't');
                     INSERT INTO operation_idempotency_keys (caller, scope, key, fingerprint, operation_id, created_at) VALUES
                        ('10.44.0.5 t', 'gateway.release', 'k1', 'f', 'op-1', 't'),
                        ('gateway', 'gateway.release-automation.fleet-retry', 'k2', 'f', 'op-3', 't'),
                        ('gateway', 'macos.app_install', 'k3', 'f', 'op-3', 't');
                     INSERT INTO activities (request_id, command, method, path, status, properties, created_at) VALUES
                        ('r1', 'gateway:auto-release:pause', 'SYSTEM', '/p', 'succeeded', '{}', 't'),
                        ('r2', 'hub:status', 'GET', '/p', 'succeeded', '{}', 't'),
                        ('r3', 'node:list', 'GET', '/p', 'succeeded', '{}', 't');
                     UPDATE activities SET target_type = iif(request_id = 'r1', 'gateway_release', 'node');
                     INSERT INTO task_project_settings VALUES
                        (1, 'claude', 'codex', 't1'), (3, 'codex', 'claude', 't2b');
                     INSERT INTO factory_project_settings VALUES (1, 'on', 'off'), (2, 'off', 'on');
                     INSERT INTO factory_dependency_merges VALUES (1, 11, 10, 0);
                     INSERT INTO factory_project_observations VALUES (2, 'acme/policy', 'main', 'sha', '{}', '[]', '[]'),
                        (1, 'acme/both', 'main', 'sha-1',
                        '{"lockfiles":["Cargo.lock"],"packages":[
                            {"ecosystem":"npm","name":"semver","version":"1.0.0"},
                            {"ecosystem":"npm","name":"semver","version":"2.0.0"},
                            {"ecosystem":"cargo","name":"semver","version":"1.0.0"}]}',
                        '[{"ecosystem":"npm","name":"semver","version":"2.0.0","latest":"2.1.0"}]',
                        '[{"ecosystem":"npm","name":"semver","version":"0.9.0","id":"GHSA-orphan"},
                          {"ecosystem":"npm","name":"semver","version":"2.0.0","id":"GHSA-two"},
                          {"ecosystem":"cargo","name":"semver","version":"1.0.0","id":"RUSTSEC-crate"}]');
                     INSERT INTO factory_maintenance_rounds VALUES (2, '2026-12-20', '[11]', NULL);
                     INSERT INTO factory_ci_places (node, place, project_id, repository, runner)
                        VALUES ('n1', 1, 1, 'acme/both', 'orbit-ci-1');
                     INSERT INTO tasks (id, project_id, number, title, brief, status, deploy_release_id, created_at, updated_at) VALUES
                        (11, 1, 1, 'Hub', 'b', 'completed', 'gateway_release:4', 't', 't'),
                        (12, 1, 2, 'App', 'b', 'completed', 'deployment:4', 't', 't');"#,
                )
                .unwrap();

            to_present_names().await.unwrap();
            migrate().await.unwrap();
            assert_eq!(schema().await, fresh);
            let left: Vec<String> = former
                .prepare("SELECT name FROM sqlite_schema WHERE name GLOB 'gateway_*' OR name GLOB 'factory_*'
                          OR sql LIKE '%technician_%' OR sql LIKE '%gateway.release%' OR sql LIKE '%gateway_url%'")
                .unwrap()
                .query_map([], |row| row.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            assert!(left.is_empty(), "{left:?}");

            let read = |query: &str| -> Vec<String> {
                former
                    .prepare(query)
                    .unwrap()
                    .query_map([], |row| row.get(0))
                    .unwrap()
                    .collect::<rusqlite::Result<_>>()
                    .unwrap()
            };
            for (query, expected) in [
                ("SELECT id || ' ' || operation_id || ' ' || outcome FROM hub_releases ORDER BY id",
                 &["4 op-1 verified", "9 op-2 running"][..]),
                ("SELECT kind FROM operations ORDER BY id", &["hub.release", "hub.release", "node.converge"]),
                ("SELECT enabled || ' ' || revision || ' ' || branch_head FROM hub_release_automation", &["1 3 head"]),
                ("SELECT last_rolled_out_hub_sha || ' ' || last_rolled_out_agent_sha FROM hub_fleet_rollout", &["hub agent"]),
                ("SELECT latest FROM hub_fleet_rollout",
                 &[r#"{"status":"succeeded","agent_sha":"agent","nodes":["n1"],"hub_sha":"hub"}"#]),
                ("SELECT host_slot || ' ' || agent_slot || ' ' || phase FROM ci_scaleset_macos_assignments",
                 &["0 slot-0 quarantined"]),
                ("SELECT target_type FROM activities ORDER BY request_id", &["hub_release", "node", "node"]),
                ("SELECT hub_url FROM github_app_registration", &["https://hub.example.com"]),
                ("SELECT caller || ' ' || scope || ' ' || key FROM operation_idempotency_keys ORDER BY key",
                 &["10.44.0.5 t hub.release k1", "hub hub.release-automation.fleet-retry k2", "hub macos.app_install k3"]),
                ("SELECT command FROM activities ORDER BY request_id", &["hub:auto-release:pause", "hub:status", "node:list"]),
                ("SELECT project_id || ' ' || ifnull(implementer_agent, '-') || ' ' || ifnull(reviewer_agent, '-') || ' '
                    || auto_merge || ' ' || maintenance FROM task_project_settings ORDER BY project_id",
                 &["1 claude codex on off", "2 - - off on", "3 codex claude off off"]),
                ("SELECT task_id || ' ' || group_id FROM task_dependency_merges", &["11 10"]),
                ("SELECT repository FROM task_project_observations ORDER BY project_id", &["acme/both", "acme/policy"]),
                ("SELECT project_id || ' ' || ifnull(instance_id, '-') || ' ' || source || ' ' || branch || ' ' || commit_sha
                    || ' ' || scan_seq FROM task_project_observations ORDER BY project_id",
                 &["1 - project main sha-1 0", "2 - project main sha 0"]),
                ("SELECT (inventory ->> ('$.packages[' || (f.value ->> 'package_index') || '].ecosystem')) || ' '
                    || (inventory ->> ('$.packages[' || (f.value ->> 'package_index') || '].version')) || ' ' || (f.value ->> 'latest')
                  FROM task_project_observations, json_each(pending_updates) f", &["npm 2.0.0 2.1.0"]),
                ("SELECT (inventory ->> ('$.packages[' || (f.value ->> 'package_index') || '].ecosystem')) || ' '
                    || (inventory ->> ('$.packages[' || (f.value ->> 'package_index') || '].version')) || ' ' || (f.value ->> 'id')
                  FROM task_project_observations, json_each(pending_advisories) f",
                 &["npm 2.0.0 GHSA-two", "cargo 1.0.0 RUSTSEC-crate"]),
                ("SELECT task_ids FROM task_maintenance_rounds", &["[11]"]),
                ("SELECT runner FROM task_ci_places", &["orbit-ci-1"]),
                ("SELECT deploy_release_id FROM tasks ORDER BY id", &["hub_release:4", "deployment:4"]),
            ] {
                assert_eq!(read(query), expected, "{query}");
            }
            // The upgraded Hub finds the release that swapped it in, to settle it.
            assert!(crate::hub_release::records::active().await.unwrap());
            // The trigger refuses a release by its present kind while the serving node is renamed.
            former
                .execute("INSERT INTO hub_rename VALUES (1, 'n1', 'hub', 1)", [])
                .unwrap();
            let refused = former
                .execute("INSERT INTO operations (id, node, kind, params, status, created_at)
                          VALUES ('op-4', 'other', 'hub.release', '{}', 'queued', 't')", [])
                .unwrap_err();
            assert!(refused.to_string().contains("hub_rename.in_progress"), "{refused}");
            db::ping().await.unwrap();
        }));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The observations of the release before they belonged to a place stay as good as they were, and only say once which
    /// package a finding is about.
    #[test]
    fn an_upgrade_keeps_observations_and_names_their_packages_by_place() {
        let (dir, app) = scratch("observations-upgrade");
        let path = dir.join("hub.db");
        laravel::testing::__run(app.scope(async || {
            leave_out(&["2027_01_01_960000_rebuild_project_observations"]).await.unwrap();
            migrate().await.unwrap();
            let hub = rusqlite::Connection::open(&path).unwrap();
            hub.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
            hub.execute_batch(
                r#"INSERT INTO projects (id, name, slug, code, type, source_access, created_at, updated_at) VALUES
                    (1, 'Good', 'good', 'GUD', 'generic', 'none', 't', 't'), (2, 'Failed', 'failed', 'FLD', 'generic', 'none', 't', 't');
                 INSERT INTO task_project_observations VALUES
                    (1, 'acme/good', 'main', 'sha-1',
                     '{"lockfiles":[],"packages":[{"ecosystem":"npm","name":"a","version":"1.0.0"},{"ecosystem":"npm","name":"b","version":"1.0.0"},{"ecosystem":"npm","name":"b","version":"2.0.0"}],"registries":true}',
                     '[{"ecosystem":"npm","name":"a","version":"1.0.0","latest":"1.1.0"},{"ecosystem":"npm","name":"b","version":"2.0.0","latest":"2.1.0"},{"ecosystem":"npm","name":"gone","version":"1.0.0","latest":"2.0.0"}]',
                     '[{"ecosystem":"npm","name":"b","version":"1.0.0","id":"GHSA-1"},{"ecosystem":"npm","name":"b","version":"1.0.0","id":"GHSA-2"},{"ecosystem":"npm","name":"b","version":"3.0.0","id":"GHSA-3"}]',
                     '{"npm":"revision"}'),
                    (2, 'acme/failed', 'main', 'sha-2', '{"lockfiles":[],"packages":[]}', '[]', '[]', NULL);"#,
            )
            .unwrap();
            to_present_names().await.unwrap();
            migrate().await.unwrap();

            let read = |query: &str| -> Vec<String> {
                let mut rows = hub.prepare(query).unwrap();
                let rows = rows.query_map([], |row| row.get(0)).unwrap();
                rows.collect::<rusqlite::Result<_>>().unwrap()
            };
            // Written as an observation writes them, so the next one with the same findings finds nothing new.
            assert_eq!(
                read("SELECT pending_updates || pending_advisories || ifnull(evidence, '-') FROM task_project_observations ORDER BY project_id"),
                [
                    concat!(
                        r#"[{"package_index":0,"latest":"1.1.0"},{"package_index":2,"latest":"2.1.0"}]"#,
                        r#"[{"package_index":1,"id":"GHSA-1"},{"package_index":1,"id":"GHSA-2"}]"#,
                        r#"{"npm":"revision"}"#
                    ),
                    "[][]-",
                ]
            );
            assert_eq!(
                read("SELECT project_id || ' ' || repository || ' ' || commit_sha || ' ' || source || ' ' || scan_seq
                      FROM task_project_observations WHERE coalesce(instance_id, observed_at, refreshed_at, release_id) IS NULL
                      ORDER BY project_id"),
                ["1 acme/good sha-1 project 0", "2 acme/failed sha-2 project 0"]
            );
            // A Project has one row of its own, and another for each Instance.
            let insert = |instance: Option<i64>| {
                hub.execute(
                    "INSERT INTO task_project_observations (project_id, instance_id, source) VALUES (1, ?1, 'instance')",
                    [instance],
                )
            };
            hub.execute_batch(
                "INSERT INTO nodes (id, name, host, created_at) VALUES ('00000000-0000-4000-8000-000000000001', 'n1', '10.0.0.1', 't');
                 INSERT INTO instances (id, project_id, node, name, status, created_at, updated_at) VALUES
                    (7, 1, '00000000-0000-4000-8000-000000000001', 'a', 'active', 't', 't'),
                    (8, 1, '00000000-0000-4000-8000-000000000001', 'b', 'active', 't', 't');",
            )
            .unwrap();
            insert(None).unwrap_err();
            insert(Some(7)).unwrap();
            insert(Some(7)).unwrap_err();
            insert(Some(8)).unwrap();
            hub.pragma_update(None, "foreign_keys", true).unwrap();
            hub.execute("DELETE FROM instances WHERE id = 7", []).unwrap();
            assert_eq!(read("SELECT ifnull(instance_id, 'project') || '' FROM task_project_observations WHERE project_id = 1"), ["project", "8"]);
            hub.execute("DELETE FROM instances", []).unwrap();
            hub.execute("DELETE FROM projects WHERE id = 1", []).unwrap();
            assert_eq!(read("SELECT repository FROM task_project_observations"), ["acme/failed"]);
        }));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The upgrade moves the URL of this Hub's own Agent pins, desired and confirmed, off the former path. Every other
    /// URL and field that holds the same text is the operator's and stays. Without a configured origin the Hub's own names
    /// tell its pins.
    #[test]
    fn an_upgrade_moves_only_the_hubs_own_agent_pins() {
        for origin in [Some("https://hub.orbit"), None] {
            upgrade_agent_pins(origin);
        }
    }

    fn upgrade_agent_pins(origin: Option<&'static str>) {
        use orbit_hub_core::{db::hub_names, release_assets::AssetOrigin};
        use serde_json::{Value, json};

        const FORMER: &str = "/api/v1/gateway/agent-assets/";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub.db");
        let key = laravel::crypt::Encrypter::generate_key(laravel::crypt::Cipher::Aes256Cbc);
        let app = configure(
            "127.0.0.1:8080",
            Env::from_iter([("APP_KEY", key)]),
            sqlite(path.to_str().unwrap()),
        )
        .with_config(move |config, _| {
            if let Some(origin) = origin {
                config.set(AssetOrigin::parse(origin).unwrap());
            }
        })
        .create();
        let commit = "a".repeat(40);
        let own = format!("https://hub.orbit{FORMER}{commit}/download?platform=darwin-arm64");
        let pin = |url: &str| json!({"url": url, "sha256": "b".repeat(64), "source": format!("x{FORMER}y"), "unit": null});
        // Each Tool's manager and package, its pin, and whether that pin moves.
        let tools = [
            ("agent", "orbit-agent", own.clone(), true),
            ("orbit", "orbit-agent", own.clone(), true),
            (
                "orbit",
                "orbit-agent",
                format!("https://mirror.example{FORMER}{commit}/download"),
                false,
            ),
            (
                "orbit",
                "orbit-agent",
                format!("https://hub.orbit{FORMER}tool.tar.gz"),
                false,
            ),
            (
                "orbit",
                "orbit-agent",
                format!("https://mirror.example/x?from={own}"),
                false,
            ),
            ("orbit", "conn", own.clone(), false),
            (
                "release",
                "tool",
                format!("https://mirror.example{FORMER}tool.tar.gz"),
                false,
            ),
        ];
        laravel::testing::__run(app.scope(async || {
            migrate_without(&[hub_names::AGENT_SLOT]).await.unwrap();
            to_present_names().await.unwrap();
            for (id, (manager, package, url, _)) in (1_i64..).zip(&tools) {
                crate::db::sql("INSERT INTO nodes (name, host, created_at) VALUES (?1, '10.0.0.1', 't')")
                    .unwrap()
                    .bind(format!("n{id}"))
                    .statement()
                    .await
                    .unwrap();
                crate::db::sql(
                    "INSERT INTO tools (id, node, manager, package, status, release, confirmed_intent, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, 'installed', ?5, ?6, 't', 't')",
                )
                .unwrap()
                .bind(100 + id)
                .bind(format!("n{id}"))
                .bind(*manager)
                .bind(*package)
                .bind(pin(url).to_string())
                .bind(json!({"desired_version": commit, "release": pin(url)}).to_string())
                .statement()
                .await
                .unwrap();
            }
            migrate().await.unwrap();
            for (id, (manager, package, url, moves)) in (1_i64..).zip(&tools) {
                let row = crate::db::sql("SELECT release, confirmed_intent FROM tools WHERE id = ?1")
                    .unwrap()
                    .bind(100 + id)
                    .select_one()
                    .await
                    .unwrap()
                    .unwrap();
                let [release, confirmed] = [0, 1].map(|column| {
                    serde_json::from_str::<Value>(&row.try_get::<String>(column).unwrap()).unwrap()
                });
                let expected = if *moves {
                    pin(&url.replace(FORMER, "/api/v1/hub/agent-assets/"))
                } else {
                    pin(url)
                };
                assert_eq!(release, expected, "{manager} {package} {url}");
                assert_eq!(confirmed, json!({"desired_version": commit, "release": expected}));
            }
        }));
    }

    #[test]
    fn additive_schema_is_installed_on_an_already_migrated_database() {
        let fresh = fresh_schema("cluster-fresh");
        let (dir, app) = scratch("cluster-upgrade");
        laravel::testing::__run(app.scope(async || {
            use crate::db;

            migrate_to_former_names().await.unwrap();
            to_present_names().await.unwrap();
            db::sql("INSERT INTO nodes (name, host, created_at) VALUES ('existing', '10.0.0.8', '2026-12-18 00:00:00+00:00')")
                .unwrap().statement().await.unwrap();
            db::sql("INSERT INTO projects (name, slug, code, type, source_access, created_at, updated_at)
                     VALUES ('Existing', 'existing', 'EXI', 'generic', 'github_app', 't', 't')")
                .unwrap().statement().await.unwrap();
            for statement in [
                "DROP TABLE vpn_cluster_answers",
                "DROP TABLE vpn_cluster_direct_answers",
                "DROP TABLE private_dns_records",
                "DROP TABLE vpn_peers",
                "DROP TABLE vpn",
                "DROP TABLE cluster_idempotency_keys",
                "DROP TABLE cluster_nodes",
                "DROP TABLE clusters",
                "DROP TABLE gateway_release_automation",
                "ALTER TABLE nodes DROP COLUMN lan_ip",
                "DROP TABLE tool_preferences",
                "DELETE FROM migrations WHERE migration = '2026_12_24_120000_tool_preferences'",
                "DROP TABLE provider_approval",
                "DELETE FROM migrations WHERE migration = '2026_12_24_180000_provider_approval'",
                "ALTER TABLE tools DROP COLUMN confirmed_intent",
                "ALTER TABLE projects DROP COLUMN mail",
                "ALTER TABLE routes DROP COLUMN mailpit",
                // A Hub from before Project icons and per-Instance AI Router credentials: projects
                // without their icon columns, and the AI Router extension's earlier tables only.
                "ALTER TABLE projects DROP COLUMN icon_revision",
                "ALTER TABLE projects DROP COLUMN icon",
                "DELETE FROM migrations WHERE migration = '2026_12_18_090000_project_icons'",
                "DROP TABLE hub_egress",
                "ALTER TABLE projects DROP COLUMN egress_allow_domains",
                "DELETE FROM migrations WHERE migration = '2026_12_21_180000_egress_allow_domains'",
                "DROP TABLE release_pipelines",
                "ALTER TABLE nodes DROP COLUMN tags",
                "DELETE FROM migrations WHERE migration = '2026_12_23_000000_release_pipelines_and_node_tags'",
                // A Hub from before Project target metadata: no external domain or bundle ID tables.
                "DROP TABLE project_external_domains",
                "DROP TABLE project_app_bundle_ids",
                "DELETE FROM migrations WHERE migration = '2026_12_19_000000_project_target_metadata'",
                // A Hub from before promoted release manifests.
                "DROP TABLE release_promotion_publications",
                "DROP TABLE release_promotion",
                "DROP TABLE release_manifests",
                "DELETE FROM migrations WHERE migration = '2026_12_19_000000_release_promotions'",
                // A Hub from before live Cluster Router LAN changes.
                "DROP TABLE cluster_router_lan_changes",
                "DELETE FROM migrations WHERE migration = '2026_12_21_090000_cluster_router_lan_changes'",
                // A Hub from before live Cluster LAN refreshes, and so before their applied upstreams.
                "DROP TABLE cluster_lan_refreshes",
                "DELETE FROM migrations WHERE migration = '2026_12_20_130000_cluster_lan_refreshes'",
                "DELETE FROM migrations WHERE migration = '2026_12_21_150000_cluster_lan_refresh_upstream'",
                // A Hub from before the task archive purge of annotations.
                "DROP TABLE annotation_purge_files",
                "DROP TABLE archived_annotation_tasks",
                "DELETE FROM migrations WHERE migration = '2026_12_20_120000_annotation_archive_purge'",
                // A Hub from before the annotation change cursor.
                "DROP TABLE annotation_changes",
                "DROP TABLE annotation_change_cursor",
                "DELETE FROM migrations WHERE migration = '2026_12_19_140000_annotation_changes'",
                "DROP TABLE annotation_deliveries",
                "DELETE FROM migrations WHERE migration = '2026_12_21_170000_annotation_deliveries'",
                // A Hub from before annotation screenshots.
                "DROP TABLE annotation_assets",
                "DELETE FROM migrations WHERE migration = '2026_12_19_130000_annotation_assets'",
                // A Hub from before the Instance of annotation tombstones.
                "DELETE FROM migrations WHERE migration = '2026_12_21_160000_annotation_tombstone_instances'",
                // A Hub from before canonical Hub annotations.
                "DROP TABLE annotation_requests",
                "DROP TABLE annotation_tombstones",
                "DROP TABLE annotation_project_sequences",
                "DROP TABLE annotations",
                "DELETE FROM migrations WHERE migration = '2026_12_19_120000_hub_annotations'",
                "DROP TABLE ai_router_instance_credentials",
                "DELETE FROM migrations WHERE migration = '2026_12_18_000000_ai_router_instance_credentials'",
                "UPDATE migrations SET batch = 42 WHERE migration = '2026_12_07_000000_schema'",
            ] {
                db::sql(statement).unwrap().statement().await.unwrap();
            }
            migrate().await.unwrap();
            let mail = db::sql("SELECT mail FROM projects WHERE slug = 'existing'")
                .unwrap().scalar::<String>().await.unwrap();
            assert_eq!(mail.as_deref(), Some("mailpit"));
            // A Project from before icons has none, at revision 0.
            let icon = db::sql(
                "SELECT icon IS NULL AND icon_revision = 0 FROM projects WHERE slug = 'existing'",
            )
            .unwrap()
            .scalar::<bool>()
            .await
            .unwrap();
            assert_eq!(icon, Some(true));
            // A Project from before target metadata declares none, and takes values once migrated.
            let id = db::sql("SELECT id FROM projects WHERE slug = 'existing'")
                .unwrap()
                .scalar::<i64>()
                .await
                .unwrap()
                .unwrap();
            let target = db::projects::ProjectTarget::ExternalDomain;
            assert!(db::projects::projects_with_target(target, "existing.example.com").await.unwrap().is_empty());
            db::projects::set_project_targets(id, target, &["existing.example.com".to_owned()])
                .await
                .unwrap();
            assert_eq!(
                db::projects::projects_with_target(target, "existing.example.com").await.unwrap(),
                [id]
            );
            let initial = db::sql("SELECT enabled FROM hub_release_automation WHERE id = 1")
                .unwrap()
                .scalar::<i64>()
                .await
                .unwrap();
            assert_eq!(initial, Some(0));
            crate::hub_release::automation::change(
                crate::hub_release::automation::Change::Enable,
            )
            .await
            .unwrap();
            migrate().await.unwrap();
            let enabled = db::sql("SELECT enabled FROM hub_release_automation WHERE id = 1")
                .unwrap()
                .scalar::<i64>()
                .await
                .unwrap();
            assert_eq!(enabled, Some(1));
            assert_eq!(schema().await, fresh);
            assert!(db::get_node("existing").await.unwrap().is_some());
            let batch = db::sql(
                "SELECT batch FROM migrations WHERE migration = '2026_12_07_000000_schema'",
            )
            .unwrap()
            .scalar::<i64>()
            .await
            .unwrap();
            assert_eq!(batch, Some(42));
        }));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn upgrading_the_previous_schema_assigns_only_unique_wireguard_hosts() {
        let (dir, app) = scratch("wireguard-upgrade");
        laravel::testing::__run(app.scope(async || {
            use crate::db;
            migrate().await.unwrap();
            let fresh = schema().await;
            orbit_hub_core::testing::before_node_ids().await;
            remove_access_schema().await;
            // An extension can add a pending migration while the core record is already present.
            db::sql("DROP TABLE probe_project_settings")
                .unwrap()
                .statement()
                .await
                .unwrap();
            db::sql("DELETE FROM migrations WHERE migration = '2026_12_08_990000_probe_project_settings'")
                .unwrap()
                .statement()
                .await
                .unwrap();
            db::sql("UPDATE migrations SET batch = 42 WHERE migration = '2026_12_07_000000_schema'")
                .unwrap()
                .statement()
                .await
                .unwrap();
            db::sql(
                "INSERT INTO nodes (name, host, created_at) VALUES
                ('unique', '10.44.0.1', '2026-12-07T00:00:00Z'),
                ('duplicate-a', '10.44.0.2', '2026-12-07T00:00:00Z'),
                ('duplicate-b', '10.44.0.2', '2026-12-07T00:00:00Z'),
                ('hostname', 'ssh.example.org', '2026-12-07T00:00:00Z'),
                ('malformed', '10.44.300.2', '2026-12-07T00:00:00Z'),
                ('lan', '192.168.6.40', '2026-12-07T00:00:00Z'),
                ('broadcast', '10.44.0.255', '2026-12-07T00:00:00Z'),
                ('unspecified', '0.0.0.0', '2026-12-07T00:00:00Z')",
            )
            .unwrap()
            .statement()
            .await
            .unwrap();

            migrate().await.unwrap();
            assert_eq!(schema().await, fresh);
            db::access::set_address("lan", Some("192.168.6.40")).await.unwrap();
            migrate().await.unwrap();
            assert_eq!(schema().await, fresh);
            for (name, address) in [
                ("unique", Some("10.44.0.1")),
                ("duplicate-a", None),
                ("duplicate-b", None),
                ("hostname", None),
                ("malformed", None),
                ("lan", None),
                ("broadcast", None),
                ("unspecified", None),
            ] {
                let node = db::get_node(name).await.unwrap().unwrap();
                assert!(node.agent, "{name}");
                assert_eq!(node.wireguard_ip.as_deref(), address, "{name}");
            }
            let batch = db::sql(
                "SELECT batch FROM migrations WHERE migration = '2026_12_07_000000_schema'",
            )
            .unwrap()
            .scalar::<i64>()
            .await
            .unwrap();
            assert_eq!(batch, Some(42));
        }));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A database only part of the earlier chain ran on lacks part of the schema: the Hub refuses to start on it.
    #[test]
    fn a_database_the_earlier_chain_left_unfinished_is_refused() {
        let (dir, app) = scratch("unfinished");
        laravel::testing::__run(app.scope(async || {
            let names = earlier();
            as_the_earlier_chain_left_it(&names[..names.len() - 1]).await;
            let err = migrate().await.unwrap_err().to_string();
            assert!(err.contains("ran 39 of the 40 earlier migrations"), "{err}");
        }));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Upgrading an existing database installs `ci_scaleset_proofs` and its single-active index,
    /// and subsequent startups preserve durable proof rows and admission enforcement.
    #[test]
    fn ci_scaleset_proofs_upgrade_preserves_durable_admission_state() {
        const MIGRATION: &str = "2026_12_15_120000_ci_scaleset_proofs";
        let fresh = fresh_schema("scaleset-upgrade-fresh");
        let (dir, app) = scratch("scaleset-upgrade");
        laravel::testing::__run(app.scope(async || {
            use crate::db::{self, scaleset};
            use chrono::Utc;
            use uuid::Uuid;

            migrate_to_former_names().await.unwrap();
            to_present_names().await.unwrap();

            // Simulate an existing post-schema database upgrading to `2026_12_15_120000_ci_scaleset_proofs`.
            db::sql("DROP TABLE ci_scaleset_proofs")
                .unwrap()
                .statement()
                .await
                .unwrap();
            db::sql("DELETE FROM migrations WHERE migration = ?1")
                .unwrap()
                .bind(MIGRATION)
                .statement()
                .await
                .unwrap();
            assert_ne!(schema().await, fresh);

            migrate().await.unwrap();
            assert_eq!(schema().await, fresh);

            let now = Utc::now();
            let first = Uuid::new_v4();
            let second = Uuid::new_v4();
            db::insert_node("sabre", "10.0.0.1", &[], now).await.unwrap();
            for op in [first, second] {
                db::sql(
                    "INSERT INTO operations (id, node, kind, params, status, created_at)
                     VALUES (?1, (SELECT id FROM nodes WHERE name = 'sabre'), 'ci.scaleset_proof', '{}', 'running', '2026-12-15T12:00:00Z')",
                )
                .unwrap()
                .bind(op.to_string())
                .statement()
                .await
                .unwrap();
            }

            let record = |operation_id: Uuid, run_id: &'static str| scaleset::NewProofRecord {
                operation_id,
                run_id,
                node: "sabre",
                organization: "hardimpactdev",
                installation_id: 1,
                repository: "hardimpactdev/orbit",
                repository_id: 2,
                scale_set_name: "orbit-proof-1",
                runner_group_id: 1,
                owner_name: "orbit-hub",
                image_alias: "orbit-ci-base",
                image_fingerprint: "deadbeef",
            };

            scaleset::insert(&record(first, "run-1"), now)
                .await
                .unwrap();
            scaleset::mark_quarantined(first, false, false, "unverified cleanup", now)
                .await
                .unwrap();
            let err = scaleset::insert(&record(second, "run-2"), now)
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains("UNIQUE constraint failed"), "{err}");

            // A subsequent restart keeps the table, partial unique index, and quarantined row intact.
            migrate().await.unwrap();
            let preserved = scaleset::active_or_quarantined().await.unwrap().unwrap();
            assert_eq!(preserved.operation_id, first);
            assert_eq!(preserved.phase, scaleset::Phase::Quarantined);
            let err = scaleset::insert(&record(second, "run-2"), now)
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains("UNIQUE constraint failed"), "{err}");

            scaleset::mark_cleaned(first, now).await.unwrap();
            scaleset::insert(&record(second, "run-2"), now)
                .await
                .unwrap();
            assert_eq!(
                scaleset::active_or_quarantined()
                    .await
                    .unwrap()
                    .unwrap()
                    .operation_id,
                second
            );
        }));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn ci_scaleset_macos_upgrade_enforces_host_wide_two_slot_cap() {
        const MIGRATION: &str = "2026_12_15_180000_ci_scaleset_macos";
        let fresh = fresh_schema("scaleset-macos-upgrade-fresh");
        let (dir, app) = scratch("scaleset-macos-upgrade");
        laravel::testing::__run(app.scope(async || {
            use crate::db::{self, scaleset_macos as mdb};
            use chrono::Utc;
            use uuid::Uuid;

            migrate_to_former_names().await.unwrap();
            to_present_names().await.unwrap();

            db::sql("DROP TABLE ci_scaleset_macos_assignments")
                .unwrap()
                .statement()
                .await
                .unwrap();
            db::sql("DROP TABLE ci_scaleset_macos_sets")
                .unwrap()
                .statement()
                .await
                .unwrap();
            db::sql("DELETE FROM migrations WHERE migration = ?1")
                .unwrap()
                .bind(MIGRATION)
                .delete()
                .await
                .unwrap();
            assert_ne!(schema().await, fresh);

            migrate().await.unwrap();
            assert_eq!(schema().await, fresh);

            let now = Utc::now();
            let op0 = Uuid::new_v4();
            let op1 = Uuid::new_v4();
            let op_dup_slot = Uuid::new_v4();
            let op_dup_label = Uuid::new_v4();
            db::insert_node("nick", "10.0.0.1", &[], now).await.unwrap();
            for op in [op0, op1, op_dup_slot, op_dup_label] {
                db::sql(
                    "INSERT INTO operations (id, node, kind, params, status, created_at)
                     VALUES (?1, (SELECT id FROM nodes WHERE name = 'nick'), 'ci.scaleset_macos_native', '{}', 'running', '2026-12-15T18:00:00Z')",
                )
                .unwrap()
                .bind(op.to_string())
                .statement()
                .await
                .unwrap();
            }

            let rec = |operation_id: Uuid,
                       run_id: &'static str,
                       host_slot: Option<u8>,
                       scale_set_name: &'static str,
                       job_name: &'static str,
                       job_id: i64| mdb::NewAssignmentRecord {
                operation_id,
                run_id,
                node: "nick",
                host_slot,
                organization: "hardimpactdev",
                organization_id: 217_877_383,
                installation_id: 164_772_419,
                repository: "hardimpactdev/orbit-ci-nick-proof",
                repository_id: 1_500_000_001,
                scale_set_name,
                runner_group_id: 1,
                workflow_path: ".github/workflows/orbit-nick-macos-proof.yml",
                git_ref: "refs/heads/main",
                head_sha: "1111111111111111111111111111111111111111",
                workflow_run_id: 1001,
                run_attempt: 1,
                job_name,
                job_id,
            };

            mdb::insert_assignment(
                &rec(op0, "nick-0", Some(0), "orbit-ci-nick-macos-proof-a", "job-a", 1),
                now,
            )
            .await
            .unwrap();
            mdb::insert_assignment(
                &rec(op1, "nick-1", Some(1), "orbit-ci-nick-macos-proof-b", "job-b", 2),
                now,
            )
            .await
            .unwrap();
            // Same-label collision on a distinct job must fail SQLite partial unique index.
            let label_err = mdb::insert_assignment(
                &rec(
                    op_dup_label,
                    "nick-dup-label",
                    None,
                    "orbit-ci-nick-macos-proof-a",
                    "job-d",
                    4,
                ),
                now,
            )
            .await
            .unwrap_err()
            .to_string();
            assert!(label_err.contains("UNIQUE constraint failed"), "{label_err}");

            mdb::mark_assignment_quarantined(op0, false, false, "unverified slot 0", now)
                .await
                .unwrap();
            // Distinct label targeting quarantined slot 0 must fail SQLite host-slot unique index.
            let err = mdb::insert_assignment(
                &rec(
                    op_dup_slot,
                    "nick-2",
                    Some(0),
                    "orbit-ci-nick-macos-proof-c",
                    "job-c",
                    3,
                ),
                now,
            )
            .await
            .unwrap_err()
            .to_string();
            assert!(err.contains("UNIQUE constraint failed"), "{err}");

            migrate().await.unwrap();
            let occ = mdb::host_slot_occupancy("nick").await.unwrap();
            assert_eq!(occ.quarantined_slots, 1);
            assert_eq!(occ.active_slots, 1);
            assert_eq!(occ.free_slot, None);
        }));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
