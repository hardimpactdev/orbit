//! The laravel application: environment, SQLite, middleware, routes and the services the Gateway
//! serves with.

use std::sync::Arc;
use std::time::Duration;

use laravel::Application;
use laravel::config::{
    Env,
    database::{ConnectionConfig, SqliteJournalMode, SqliteOptions, SqliteSynchronous},
    logging::LogLevel,
};
use laravel::foundation::{ApplicationBuilder, StartupError};
use laravel::http::middleware::{
    ConvertEmptyStringsToNull, HandleCors, SpoofMethods, TrimStrings, TrustHosts,
};

use crate::{AppState, Config, access::WireGuardNetwork, api, mcp, operations, presence};

laravel::db::migrations!(fn gateway_migrations = "database/migrations");

#[expect(
    clippy::duplicate_mod,
    reason = "Laravel registers the migration in a private module and startup reuses it for databases that already recorded it"
)]
#[path = "../database/migrations/2026_12_07_000000_schema.rs"]
pub(crate) mod schema_migration;

/// The settings passed into Laravel's environment. laravel-rust
/// also reads Laravel's names (`DB_*`, `LOG_CHANNEL`, `QUEUE_CONNECTION`) with its own allowed
/// values, so everything else is configured here from `ORBIT_*`.
const PASSED_THROUGH: [&str; 4] = [
    "APP_KEY",
    "APP_CIPHER",
    "APP_PREVIOUS_KEYS",
    orbit_extension::task_merge::TRUSTED_REVIEWERS_ENV,
];

/// The name of the Gateway's SQLite connection, the default one.
const CONNECTION: &str = "gateway";

/// Splits `ORBIT_LISTEN` (`host:port`) into the server's host and port.
pub fn listen_address(listen: &str) -> anyhow::Result<(String, u16)> {
    let (host, port) = listen
        .rsplit_once(':')
        .ok_or_else(|| anyhow::anyhow!("ORBIT_LISTEN must be host:port"))?;
    let port = port
        .parse()
        .map_err(|_| anyhow::anyhow!("ORBIT_LISTEN must end in a port number"))?;
    let host = host.trim_start_matches('[').trim_end_matches(']');
    anyhow::ensure!(!host.is_empty(), "ORBIT_LISTEN must name a host");
    Ok((host.to_owned(), port))
}

/// `ORBIT_DB` in WAL mode. One connection: the Gateway's writes stay serial, as they were behind
/// one rusqlite connection, and a transaction never waits on another writer.
pub(crate) fn sqlite(path: &str) -> ConnectionConfig {
    ConnectionConfig::sqlite(
        SqliteOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .busy_timeout(Duration::from_secs(5)),
    )
    .max_connections(1)
}

fn migrations() -> laravel::db::Migrations {
    let mut migrations = gateway_migrations();
    migrations.add(crate::extensions::registry().migrations());
    migrations
}

fn without_nats_wire_trace(level: &LogLevel) -> LogLevel {
    // Transport traces include auth callout payloads, which carry reusable grants.
    format!("{},async_nats::connection=off", level.as_str())
        .parse()
        .expect("a valid log filter with the NATS transport target disabled")
}

/// The application without services: configuration, database, middleware and routes. `listen` is
/// `ORBIT_LISTEN`, already checked by [`listen_address`].
pub fn configure(listen: &str, env: Env, database: ConnectionConfig) -> ApplicationBuilder {
    let (host, port) = listen_address(listen).expect("ORBIT_LISTEN is checked at startup");
    let url = format!("http://{listen}");
    let level = std::env::var("RUST_LOG").ok();
    Application::configure()
        .replace_env(env)
        .with_config(move |config, env| {
            #[cfg(test)]
            config.set(WireGuardNetwork::testing());
            for extension in crate::extensions::registry().iter() {
                extension.configure(config, env);
            }
            config.app.url = url;
            config.server.host = host;
            config.server.port = port;
            if let Some(level) = level.and_then(|l| l.parse().ok()) {
                config.logging.level = level;
            }
            config.logging.level = without_nats_wire_trace(&config.logging.level);
            for channel in &mut config.logging.channels {
                channel.level = channel.level.as_ref().map(without_nats_wire_trace);
            }
            config.database.add_connection(CONNECTION, database);
            config.database.default = CONNECTION.into();
        })
        .with_migrations(migrations())
        .with_services(|services| {
            for extension in crate::extensions::registry().iter() {
                extension.services(services);
            }
            services.singleton_as(|app| async move {
                let state = app.resolve::<AppState>().await?;
                Ok(Arc::new(crate::extension_host::GatewayHost::new(state))
                    as Arc<dyn orbit_extension::Host>)
            });
        })
        .with_middleware(|middleware, _| {
            // The API answers any Host it is reached on, takes JSON as sent, and has no browser clients.
            middleware
                .remove::<TrustHosts>()
                .remove::<HandleCors>()
                .remove::<SpoofMethods>()
                .remove::<TrimStrings>()
                .remove::<ConvertEmptyStringsToNull>();
        })
        .with_errors(|errors, _| {
            // Errors the framework raises itself (no route, wrong method, a panic) answer with the
            // Gateway's envelope too, never an HTML page.
            errors.respond(|response, _error, _request| {
                laravel::http::IntoResponse::into_response(api::ApiError::from_status(
                    response.status(),
                ))
            });
        })
        .with_routing(|routing, _| {
            routing.routes(api::routes);
        })
}

/// Installs the application router for MCP dispatch after the HTTP routes are built.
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

/// The Gateway needs `APP_KEY` to read and write every stored secret, so it does not start without
/// a valid one.
pub(crate) fn check_key() -> laravel::Result<()> {
    laravel::crypt::encrypt_string("")
        .map(|_| ())
        .map_err(|err| laravel::Error::msg(format!("APP_KEY: {err}")))
}

/// Applies the Gateway schema before the serving application starts.
pub(crate) async fn migrate() -> laravel::Result<()> {
    let migrations = migrations();
    let migrator = laravel_database::db::migrations::Migrator {
        connection: laravel::db::default_connection()?,
        migrations: &migrations,
    };
    migrator
        .migrate(|name| tracing::info!(migration = name, "applying migration"))
        .await?;
    // The core migration may already be recorded even when an extension migration just ran.
    crate::db::transaction(async |tx| schema_migration::migrate(tx).await).await
}

/// The application without the serving parts, for a one-off command on the Gateway's database
/// at `db_path`. It runs no migration: the serving Gateway owns the schema.
pub fn tool(db_path: &str, network: Option<WireGuardNetwork>) -> Application {
    tool_with_database(sqlite(db_path), network)
}

pub(crate) fn offline_tool(db_path: &std::path::Path, read_only: bool) -> Application {
    let options = SqliteOptions::new().filename(db_path).read_only(read_only);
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
    configure("127.0.0.1:0", env, database)
        .with_config(move |config, _| {
            if let Some(network) = network {
                config.set(network);
            }
        })
        .create()
}

/// The serving Gateway: the application, the state it shares, migrations, resumed Operations and
/// the presence and node state view.
pub fn serve(config: Config) -> Result<Application, StartupError> {
    let env = Env::from_iter(
        PASSED_THROUGH
            .into_iter()
            .filter_map(|name| std::env::var(name).ok().map(|value| (name, value))),
    );
    let listen = config.listen.clone();
    let database = sqlite(&config.db_path);
    let serving = config.serving.clone();
    let network = config.wireguard_network;
    let config = Arc::new(config);
    let builder = configure(&listen, env, database)
        .with_config(move |config, _| {
            config.set(network);
        })
        .with_services(move |services| {
            services.singleton(move |_| {
                let config = Arc::clone(&config);
                async move {
                    let state = AppState::connect(&config)
                        .await
                        .map_err(|err| laravel::Error::msg(format!("{err:#}")))?;
                    Ok(with_realtime_access_hook(with_access_hooks(state)))
                }
            });
        })
        .booted(async move |app| {
            check_key()?;
            migrate().await?;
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
            // Agents can request a snapshot as soon as the auth callout admits them.
            let requests = crate::websocket_apps::start(&state)
                .await
                .map_err(|err| laravel::Error::msg(format!("websocket registry: {err:#}")))?;
            crate::websocket_apps::sync(&state).await.map_err(|err| {
                laravel::Error::msg(format!("publish websocket registry: {err:#}"))
            })?;
            let websocket = (*state).clone();
            laravel::task::spawn(async move {
                crate::websocket_apps::serve(websocket, requests).await;
                tracing::error!("websocket snapshot subscription ended");
                std::process::exit(1);
            });
            let requests = crate::conn_relay::start(&state)
                .await
                .map_err(|error| laravel::Error::msg(format!("Conn relay inventory: {error:#}")))?;
            let conn = (*state).clone();
            laravel::task::spawn(crate::conn_relay::serve(conn, requests));
            let callout = (*state).clone();
            laravel::task::spawn(async move {
                // Without the callout no agent can connect; systemd restarts the Gateway.
                if let Err(err) = crate::nats_auth::run(callout).await {
                    tracing::error!(%err, "NATS auth callout ended");
                }
                std::process::exit(1);
            });
            let relay = (*state).clone();
            laravel::task::spawn(async move {
                // The relay serves node object reads and GitHub credentials. Systemd restarts the Gateway if it ends.
                if let Err(err) = crate::objects::serve_node_requests(relay).await {
                    tracing::error!(%err, "node relay ended");
                }
                std::process::exit(1);
            });
            let pulls = crate::realtime::replay::start(&state)
                .await
                .map_err(|error| laravel::Error::msg(format!("NATS event replay: {error:#}")))?;
            laravel::task::spawn(crate::realtime::replay::serve((*state).clone(), pulls));
            let receipts = state
                .bus
                .setup()
                .await
                .map_err(|err| laravel::Error::msg(format!("NATS JetStream: {err:#}")))?;
            let router = (*state).clone();
            laravel::task::spawn(async move {
                // Without receipts no Operation can finish; systemd restarts the Gateway.
                let running = |order: String| async move {
                    let Some(op) = order.split('.').next().and_then(|id| id.parse().ok()) else {
                        return false;
                    };
                    matches!(
                        crate::db::get_operation(op).await,
                        Ok(Some(op)) if op.status == crate::db::Status::Running
                    )
                };
                if let Err(err) = router.bus.route_receipts(receipts, running).await {
                    tracing::error!(%err, "receipt consumer ended");
                }
                std::process::exit(1);
            });
            // Presence and node state first: the view is seeded from the KV buckets before a resumed job or a request
            // reads it, so every node that is online counts as online from the start.
            presence::start(&state)
                .await
                .map_err(|err| laravel::Error::msg(format!("NATS KV: {err:#}")))?;
            operations::resume(&state).await?;
            // Extension workflows inspect the final status of interrupted Operations.
            for extension in crate::extensions::registry().iter() {
                crate::extensions::reconcile_runtime(extension.slug()).await;
            }
            crate::extensions::schedule::start()?;
            let conn = (*state).clone();
            laravel::task::spawn(async move {
                if let Err(error) = crate::conn_relay::observations(&conn).await {
                    tracing::error!(%error, "Conn observation consumer ended");
                }
                std::process::exit(1);
            });
            laravel::task::spawn(crate::gateway_release::automation::run((*state).clone()));
            // Node intermediates renew before they run out, converge or not; a lost timer loses only renewals.
            laravel::task::spawn(crate::pki::renewal::run((*state).clone()));
            let runs = (*state).clone();
            laravel::task::spawn(async move {
                // Without it no Schedule run is recorded; systemd restarts the Gateway.
                if let Err(err) = crate::schedule_runs::run(runs).await {
                    tracing::error!(%err, "Schedule run listener ended");
                }
                std::process::exit(1);
            });
            let notices = (*state).clone();
            laravel::task::spawn(async move {
                if let Err(err) = crate::power_notices::run(notices).await {
                    tracing::error!(%err, "power notice listener ended");
                }
                std::process::exit(1);
            });
            let progress = (*state).clone();
            laravel::task::spawn(async move {
                // Phase reports only add detail; a lost listener loses no Operation.
                if let Err(err) = operations::progress::run(progress).await {
                    tracing::error!(%err, "progress listener ended");
                }
            });
            // Record events only inform clients; a lost publisher loses no state.
            laravel::task::spawn(crate::realtime::run((*state).clone()));
            let deploys = (*state).clone();
            laravel::task::spawn(async move {
                // Automatic deployment of production Instances, every minute at second 30.
                operations::auto_deploy::run(deploys).await;
            });
            tracing::info!(subjects = %state.subject_prefix, "orbit-gateway started");
            Ok(())
        });
    with_mcp(builder)
}

fn with_access_hooks(mut state: AppState) -> AppState {
    state.access_hooks = Arc::new(vec![Arc::new(operations::conn::AccessRemoval)]);
    state
}

pub(crate) fn with_realtime_access_hook(mut state: AppState) -> AppState {
    Arc::make_mut(&mut state.access_hooks).insert(0, Arc::new(crate::nats_auth::AccessRemoval));
    state
}

/// A test application: an in-memory database that each test migrates and rolls back, a fresh
/// `APP_KEY`, and a NATS client that never reaches a server.
#[cfg(test)]
pub fn testing() -> Application {
    testing_with(|_| {})
}

/// [`testing`] after `change` adjusts the Gateway's settings.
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
    with_mcp(builder).expect("build the MCP test Gateway")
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
    configure(
        "127.0.0.1:8080",
        env,
        ConnectionConfig::new("sqlite::memory:"),
    )
    .refresh_database()
    .with_services(move |services| {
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
    })
}

/// A test Gateway on the SQLite file `path`, whose orders `agent` takes: two of them in turn on one file are a Gateway
/// and the same Gateway after a restart.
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

/// [`testing_on`] with the SSH step `bootstrap` takes, so one stand-in sees the SSH steps of a Gateway and of the same
/// Gateway after a restart.
#[cfg(test)]
pub fn testing_on_with(
    path: &std::path::Path,
    key: &str,
    agent: Arc<crate::bus::fake::Agent>,
    bootstrap: Arc<crate::bootstrap::testing::FakeBootstrap>,
) -> Application {
    testing_on_changed(path, key, agent, bootstrap, |_| {})
}

/// [`testing_on_with`] after `change` adjusts the Gateway's settings.
#[cfg(test)]
pub fn testing_on_changed(
    path: &std::path::Path,
    key: &str,
    agent: Arc<crate::bus::fake::Agent>,
    bootstrap: Arc<crate::bootstrap::testing::FakeBootstrap>,
    change: fn(&mut AppState),
) -> Application {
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
            async move {
                api::tests::seed_serving().await?;
                let mut state = with_access_hooks(AppState::offline().await);
                state.bus = Arc::new(
                    crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix)
                        .with_agent(agent),
                );
                state.bootstrap = bootstrap;
                // The presence bucket outlives a Gateway: a Gateway started again on the same file sees it.
                state.presence = crate::presence::Presence::bucket_for(&path);
                change(&mut state);
                Ok(state)
            }
        });
    })
    .create()
}

#[cfg(test)]
mod tests {
    use laravel_database::db::migrations::MigrationsInternals as _;

    use super::*;

    #[test]
    fn gateway_log_channels_exclude_nats_wire_traces() {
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
    fn the_gateway_needs_a_valid_app_key() {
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

    #[test]
    fn the_gateway_database_is_wal_and_migrates_once() {
        let dir = std::env::temp_dir().join(format!("orbit-gateway-wal-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("gateway.db");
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

    /// The schema as SQLite reports it: each column with its type, `NOT NULL`, default and key, each foreign key, and
    /// each index and trigger with its SQL.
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
                WHERE type IN ('index', 'trigger')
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
        let source = include_str!("../database/migrations/2026_12_07_000000_schema.rs");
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
    async fn as_the_earlier_chain_left_it(names: &[&str]) {
        remove_access_schema().await;
        let mut statements = vec![
            "ALTER TABLE nodes ADD COLUMN settings_backfilled INTEGER NOT NULL DEFAULT 0".to_owned(),
            "ALTER TABLE nodes ADD COLUMN last_seen TEXT".to_owned(),
            "ALTER TABLE tools DROP COLUMN confirmed_intent".to_owned(),
            "ALTER TABLE routes DROP COLUMN restricted_proxy".to_owned(),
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
            "DROP TABLE gateway_releases".to_owned(),
            "DROP TABLE gateway_release_automation".to_owned(),
            "DELETE FROM migrations".to_owned(),
            "DROP TABLE ai_router_guarded_instances".to_owned(),
            "DROP TABLE ai_router_setups".to_owned(),
            "DROP TABLE task_publications".to_owned(),
            "DROP TABLE task_project_publish_modes".to_owned(),
            "DROP TABLE task_workflows".to_owned(),
            "DROP TABLE task_handoffs".to_owned(),
            "DROP TABLE model_prices".to_owned(),
            "DROP TABLE task_agents".to_owned(),
            "DROP TABLE task_instances".to_owned(),
            "DROP TABLE instance_restricted_guests".to_owned(),
            "DROP TABLE task_feedback_fixups".to_owned(),
            "DROP TABLE tasks".to_owned(),
            "DROP TABLE task_project_checks".to_owned(),
            "DROP TABLE task_project_settings".to_owned(),
            "DROP TABLE factory_maintenance_rounds".to_owned(),
            "DROP TABLE factory_ci_places".to_owned(),
            "DROP TABLE factory_project_observations".to_owned(),
            "DROP TABLE factory_dependency_merges".to_owned(),
            "DROP TABLE factory_project_settings".to_owned(),
            "DROP TABLE vault_items".to_owned(),
            "DROP TABLE vault_setups".to_owned(),
            "DROP TABLE metrics_stack".to_owned(),
            "DROP TABLE metrics_credentials".to_owned(),
            "DROP TABLE metrics_pending_password".to_owned(),
            "DROP TABLE metrics_exporters".to_owned(),
            "DROP TABLE analytics_credentials".to_owned(),
            "DROP TABLE analytics_stack".to_owned(),
            "DROP TABLE analytics_runtime".to_owned(),
            "DROP TABLE analytics_tracking".to_owned(),
            "DROP TABLE conn_profile_bindings".to_owned(),
            "DROP TABLE conn_profiles".to_owned(),
            "DROP TRIGGER project_document_search_insert".to_owned(),
            "DROP TRIGGER project_document_search_move".to_owned(),
            "DROP TRIGGER project_document_search_delete".to_owned(),
            "DROP TABLE project_document_search".to_owned(),
            "DROP TABLE project_document_cleanup".to_owned(),
            "DROP TABLE project_document_versions".to_owned(),
            "DROP TABLE project_document_entries".to_owned(),
            "DROP TABLE project_document_storages".to_owned(),
            "DROP TABLE probe_project_settings".to_owned(),
            "DROP TABLE probe_secrets".to_owned(),
            "DROP TABLE probe_dependent_secrets".to_owned(),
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
        let dir = std::env::temp_dir().join(format!("orbit-gateway-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let app = configure(
            "127.0.0.1:8080",
            Env::from_iter([(
                "APP_KEY",
                laravel::crypt::Encrypter::generate_key(laravel::crypt::Cipher::Aes256Cbc),
            )]),
            sqlite(dir.join("gateway.db").to_str().unwrap()),
        )
        .create();
        (dir, app)
    }

    /// A database every earlier migration ran on is taken as the schema: it keeps its rows, loses the columns and
    /// tables nothing reads (the heartbeat column `last_seen` and the dev-server bookkeeping too), and records only the
    /// schema migration.
    #[test]
    fn a_database_the_earlier_chain_built_is_adopted() {
        let (dir, app) = scratch("adopt");
        laravel::testing::__run(app.scope(async || {
            migrate().await.unwrap();
            let fresh = schema().await;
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
            assert_ne!(schema().await, fresh);

            migrate().await.unwrap();
            let adopted = schema().await;
            assert!(!adopted.contains("caddy_backups"));
            assert_eq!(adopted, fresh);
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

    #[test]
    fn additive_schema_is_installed_on_an_already_migrated_database() {
        let (dir, app) = scratch("cluster-upgrade");
        laravel::testing::__run(app.scope(async || {
            use crate::db;

            migrate().await.unwrap();
            let fresh = schema().await;
            db::insert_node("existing", "10.0.0.8", &[], chrono::Utc::now())
                .await
                .unwrap();
            db::sql("INSERT INTO projects (name, slug, code, type, source_access, created_at, updated_at)
                     VALUES ('Existing', 'existing', 'EXI', 'generic', 'github_app', 't', 't')")
                .unwrap().statement().await.unwrap();
            for statement in [
                "DROP TABLE vpn_cluster_answers",
                "DROP TABLE private_dns_records",
                "DROP TABLE vpn_peers",
                "DROP TABLE vpn",
                "DROP TABLE cluster_idempotency_keys",
                "DROP TABLE cluster_nodes",
                "DROP TABLE clusters",
                "DROP TABLE gateway_release_automation",
                "ALTER TABLE nodes DROP COLUMN lan_ip",
                "ALTER TABLE tools DROP COLUMN confirmed_intent",
                "ALTER TABLE projects DROP COLUMN mail",
                "DROP INDEX routes_mailpit_node",
                "ALTER TABLE routes DROP COLUMN mailpit",
                "UPDATE migrations SET batch = 42 WHERE migration = '2026_12_07_000000_schema'",
            ] {
                db::sql(statement).unwrap().statement().await.unwrap();
            }
            migrate().await.unwrap();
            let mail = db::sql("SELECT mail FROM projects WHERE slug = 'existing'")
                .unwrap().scalar::<String>().await.unwrap();
            assert_eq!(mail.as_deref(), Some("mailpit"));
            let initial = db::sql("SELECT enabled FROM gateway_release_automation WHERE id = 1")
                .unwrap()
                .scalar::<i64>()
                .await
                .unwrap();
            assert_eq!(initial, Some(0));
            crate::gateway_release::automation::change(
                crate::gateway_release::automation::Change::Enable,
            )
            .await
            .unwrap();
            migrate().await.unwrap();
            let enabled = db::sql("SELECT enabled FROM gateway_release_automation WHERE id = 1")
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

    /// A database only part of the earlier chain ran on lacks part of the schema: the Gateway refuses to start on it.
    #[test]
    fn a_database_the_earlier_chain_left_unfinished_is_refused() {
        let (dir, app) = scratch("unfinished");
        laravel::testing::__run(app.scope(async || {
            migrate().await.unwrap();
            let names = earlier();
            as_the_earlier_chain_left_it(&names[..names.len() - 1]).await;
            let err = migrate().await.unwrap_err().to_string();
            assert!(err.contains("ran 39 of the 40 earlier migrations"), "{err}");
        }));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
