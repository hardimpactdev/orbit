//! The laravel application: environment, SQLite, middleware, routes and the services the Gateway
//! serves with.

use std::sync::Arc;
use std::time::Duration;

use laravel::Application;
use laravel::config::{Env, database::ConnectionConfig};
use laravel::db::sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqliteSynchronous};
use laravel::foundation::ApplicationBuilder;
use laravel::http::middleware::{
    ConvertEmptyStringsToNull, HandleCors, SpoofMethods, TrimStrings, TrustHosts,
};

use crate::{AppState, Config, api, converge, heartbeats, operations};

/// The encryption settings, the only variables laravel-rust reads from the process. laravel-rust
/// also reads Laravel's names (`DB_*`, `LOG_CHANNEL`, `QUEUE_CONNECTION`) with its own allowed
/// values, so everything else is configured here from `ORBIT_*`.
const PASSED_THROUGH: [&str; 3] = ["APP_KEY", "APP_CIPHER", "APP_PREVIOUS_KEYS"];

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
        SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .busy_timeout(Duration::from_secs(5)),
    )
    .max_connections(1)
}

fn migrations() -> laravel::db::Migrations {
    laravel::db::migrations!("database/migrations")
}

/// The application without services: configuration, database, middleware and routes. `listen` is
/// `ORBIT_LISTEN`, already checked by [`listen_address`].
pub fn configure(listen: &str, env: Env, database: ConnectionConfig) -> ApplicationBuilder {
    let (host, port) = listen_address(listen).expect("ORBIT_LISTEN is checked at startup");
    let url = format!("http://{listen}");
    let level = std::env::var("RUST_LOG").ok();
    Application::configure()
        .replace_env(env)
        .with_config(move |config, _| {
            config.app.url = url;
            config.server.host = host;
            config.server.port = port;
            if let Some(level) = level.and_then(|l| l.parse().ok()) {
                config.logging.level = level;
            }
            config.database.add_connection(CONNECTION, database);
            config.database.default = CONNECTION.into();
        })
        .with_migrations(migrations())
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

/// The Gateway needs `APP_KEY` to read and write every stored secret, so it does not start without
/// a valid one.
pub(crate) fn check_key() -> laravel::Result<()> {
    laravel::crypt::encrypt_string("")
        .map(|_| ())
        .map_err(|err| laravel::Error::msg(format!("APP_KEY: {err}")))
}

/// Runs the migrations the database has not seen, as the Gateway does when it starts.
pub(crate) async fn migrate() -> laravel::Result<()> {
    let migrations = migrations();
    let migrator = laravel_database::db::migrations::Migrator {
        connection: laravel::db::default_connection()?,
        migrations: &migrations,
    };
    migrator
        .migrate(|name| tracing::info!(migration = name, "applying migration"))
        .await?;
    Ok(())
}

/// The application without the serving parts, for a one-off command on the Gateway's database
/// at `db_path`. It runs no migration: the serving Gateway owns the schema.
pub fn tool(db_path: &str) -> Application {
    let env = Env::from_iter(
        PASSED_THROUGH
            .into_iter()
            .filter_map(|name| std::env::var(name).ok().map(|value| (name, value))),
    );
    configure("127.0.0.1:0", env, sqlite(db_path)).create()
}

/// The serving Gateway: the application, the state it shares, migrations, resumed Operations and
/// the heartbeat listener.
pub fn serve(config: Config) -> ApplicationBuilder {
    let env = Env::from_iter(
        PASSED_THROUGH
            .into_iter()
            .filter_map(|name| std::env::var(name).ok().map(|value| (name, value))),
    );
    let listen = config.listen.clone();
    let database = sqlite(&config.db_path);
    let config = Arc::new(config);
    configure(&listen, env, database)
        .with_services(move |services| {
            services.singleton(move |_| {
                let config = Arc::clone(&config);
                async move {
                    AppState::connect(&config)
                        .await
                        .map_err(|err| laravel::Error::msg(format!("{err:#}")))
                }
            });
        })
        .booted(async |app| {
            check_key()?;
            migrate().await?;
            let backfilled = crate::db::node_settings::backfill_role_settings().await?;
            if backfilled > 0 {
                tracing::info!(
                    nodes = backfilled,
                    "backfilled node role settings from node.add"
                );
            }
            let rotated = crate::db::secrets::reencrypt().await?;
            if rotated > 0 {
                tracing::info!(
                    values = rotated,
                    "encrypted secrets again with the current APP_KEY"
                );
            }
            let confined = crate::operations::process_environment::confine_stored().await?;
            if confined != Default::default() {
                tracing::warn!(
                    processes = confined.processes,
                    project_processes = confined.project_processes,
                    "cleared stored environment files outside the Instance workspace"
                );
            }
            let state = app.resolve::<AppState>().await?;
            let callout = (*state).clone();
            laravel::task::spawn(async move {
                // Without the callout no agent can connect; systemd restarts the Gateway.
                if let Err(err) = crate::nats_auth::run(callout).await {
                    tracing::error!(%err, "NATS auth callout ended");
                }
                std::process::exit(1);
            });
            let (relay, prefix) = (state.nats.clone(), state.subject_prefix.to_string());
            laravel::task::spawn(async move {
                // Without the object relay no agent can read an object; systemd restarts the Gateway.
                if let Err(err) = crate::objects::serve(relay, prefix).await {
                    tracing::error!(%err, "object relay ended");
                }
                std::process::exit(1);
            });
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
            // Heartbeats first: a resumed job judges a node's liveness by the heartbeats this
            // Gateway takes, never by a last_seen from before the restart. The subscriber restarts
            // itself on NATS drops or stalls while reporting Unknown liveness until it recovers.
            laravel::task::spawn(heartbeats::run((*state).clone()));
            operations::resume(&state).await?;
            let runs = (*state).clone();
            laravel::task::spawn(async move {
                // Without it no Schedule run is recorded; systemd restarts the Gateway.
                if let Err(err) = crate::schedule_runs::run(runs).await {
                    tracing::error!(%err, "Schedule run listener ended");
                }
                std::process::exit(1);
            });
            let states = (*state).clone();
            laravel::task::spawn(async move {
                // Without node states every converge sends all work; systemd restarts it.
                if let Err(err) = converge::listen(states).await {
                    tracing::error!(%err, "node state listener ended");
                }
                std::process::exit(1);
            });
            let github = (*state).clone();
            // Keeps the App's token fresh in every running dev Instance; a lost loop loses only freshness.
            laravel::task::spawn(crate::github::refresh(github));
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
            // Websocket nodes that missed a registry change take it once they are online.
            laravel::task::spawn(crate::api::websockets::catch_up((*state).clone()));
            tracing::info!(subjects = %state.subject_prefix, "orbit-gateway started");
            Ok(())
        })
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
        services.singleton(move |_| async move {
            let mut state = AppState::offline().await;
            change(&mut state);
            Ok(state)
        });
    })
    .create()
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
    configure(
        "127.0.0.1:8080",
        env,
        sqlite(path.to_str().expect("a UTF-8 path")),
    )
    .with_services(move |services| {
        services.singleton(move |_| {
            let agent = Arc::clone(&agent);
            let bootstrap = Arc::clone(&bootstrap);
            async move {
                let mut state = AppState::offline().await;
                state.bus = Arc::new(
                    crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix)
                        .with_agent(agent),
                );
                state.bootstrap = bootstrap;
                change(&mut state);
                Ok(state)
            }
        });
    })
    .create()
}

#[cfg(test)]
mod tests {
    use super::*;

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
            // Each migration file ran once.
            let files =
                std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/database/migrations"))
                    .unwrap()
                    .count();
            assert_eq!(ran, files as i64);
            crate::db::ping().await.unwrap();
        }));
        // SQLite header bytes 18 and 19 are 2 in WAL mode.
        let header = std::fs::read(&path).unwrap();
        assert_eq!(&header[18..20], &[2, 2]);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
