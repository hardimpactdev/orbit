//! Common Hub application and SQLite setup.
use crate::api;
use laravel::Application;
use laravel::config::{
    Env,
    database::{ConnectionConfig, SqliteJournalMode, SqliteOptions, SqliteSynchronous},
    logging::LogLevel,
};
use laravel::foundation::ApplicationBuilder;
use laravel::http::middleware::{
    ConvertEmptyStringsToNull, HandleCors, SpoofMethods, TrimStrings, TrustHosts,
};
use std::path::{Path, PathBuf};
use std::time::Duration;

laravel::db::migrations!(fn hub_migrations = "database/migrations");

#[expect(
    clippy::duplicate_mod,
    reason = "Laravel registers the migration in a private module and startup reuses it for databases that already recorded it"
)]
#[path = "../database/migrations/2026_12_07_000000_schema.rs"]
pub mod schema_migration;

#[expect(
    clippy::duplicate_mod,
    reason = "Laravel registers the migration in a private module; tests run the adoption on fleets they seed"
)]
#[doc(hidden)]
#[path = "../database/migrations/2026_12_18_120000_dns_role_on_vpn_owner.rs"]
pub mod dns_role_migration;

#[expect(
    clippy::duplicate_mod,
    reason = "Laravel registers the migration in a private module; a release that gives way puts its renames back"
)]
#[path = "../database/migrations/2026_12_27_130000_scaleset_macos_agent_slot.rs"]
pub mod agent_slot_migration;

/// Adds the optional GitHub App webhook subscription observation.
pub const ADD_WEBHOOK_EVENTS: &str = "ALTER TABLE github_app ADD COLUMN webhook_events TEXT";

/// The name of the Hub's SQLite connection, the default one.
const CONNECTION: &str = "hub";

/// Laravel's base path for every Hub application. Laravel reads `lang/*.json` there when it builds an
/// application, and its default is the working directory: a Hub command run in a project's checkout would take
/// that project's translations, or fail on them. Nothing can exist under a device file.
const NO_BASE_PATH: &str = "/dev/null";

/// The absolute form of a database path. `ORBIT_DB` may be relative to the working directory, and Laravel
/// resolves a relative path against its base path instead.
pub fn database_file(path: impl AsRef<Path>) -> PathBuf {
    let path = path.as_ref();
    // Fails only for an empty path or without a working directory; opening the database then reports it.
    std::path::absolute(path).unwrap_or_else(|_| path.to_owned())
}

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

/// `ORBIT_DB` in WAL mode. One connection: the Hub's writes stay serial, as they were behind
/// one rusqlite connection, and a transaction never waits on another writer.
pub fn sqlite(path: &str) -> ConnectionConfig {
    connection(path, true)
}

/// [`sqlite`] for the Hub that serves: it never makes a missing database.
pub fn existing_sqlite(path: &str) -> ConnectionConfig {
    connection(path, false)
}

fn connection(path: &str, create: bool) -> ConnectionConfig {
    ConnectionConfig::sqlite(
        SqliteOptions::new()
            .filename(database_file(path))
            .create_if_missing(create)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .busy_timeout(Duration::from_secs(5)),
    )
    .max_connections(1)
}

pub fn migrations() -> laravel::db::Migrations {
    let mut migrations = hub_migrations();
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
/// `ORBIT_LISTEN`, already checked by [`listen_address`]. Who serves sets the WireGuard network; a test has one from the start.
pub fn configure(listen: &str, env: Env, database: ConnectionConfig) -> ApplicationBuilder {
    let app = configure_without_network(listen, env, database);
    #[cfg(any(test, feature = "test-fixtures"))]
    let app = app.with_config(|config, _| {
        config.set(crate::access::WireGuardNetwork::testing());
    });
    app
}

/// [`configure`] for a command that may know no WireGuard network. A test does not give it one either.
pub fn configure_without_network(
    listen: &str,
    env: Env,
    database: ConnectionConfig,
) -> ApplicationBuilder {
    let (host, port) = listen_address(listen).expect("ORBIT_LISTEN is checked at startup");
    let url = format!("http://{listen}");
    let level = std::env::var("RUST_LOG").ok();
    Application::configure()
        .replace_env(env)
        .with_config(move |config, env| {
            config.set(crate::access::TrustedProxies::default());
            config.set(crate::access::HubHosts::default());
            for extension in crate::extensions::registry().iter() {
                extension.configure(config, env);
            }
            config.app.base_path = NO_BASE_PATH.into();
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
        .with_middleware(|middleware, config| {
            // Keep laravel-rust's kernel proxy filter aligned with `ORBIT_TRUSTED_PROXIES`;
            // otherwise the kernel strips `X-Forwarded-For` and `X-Forwarded-Proto` before
            // `identify_caller` runs, failing every proxied request closed to `0.0.0.0`.
            let trusted = config.section::<crate::access::TrustedProxies>();
            if !trusted.is_empty() {
                middleware.trust_proxies(trusted.addresses().iter().map(ToString::to_string));
            }
            // The API takes JSON as sent and has no browser clients. Admission checks the request's Host against
            // `access::HubHosts` itself, so a refusal has the API's envelope and also applies under test.
            middleware
                .remove::<TrustHosts>()
                .remove::<HandleCors>()
                .remove::<SpoofMethods>()
                .remove::<TrimStrings>()
                .remove::<ConvertEmptyStringsToNull>();
        })
        .with_errors(|errors, _| {
            // Errors the framework raises itself (no route, wrong method, a panic) answer with the
            // Hub's envelope too, never an HTML page.
            errors.respond(|response, _error, _request| {
                laravel::http::IntoResponse::into_response(api::ApiError::from_status(
                    response.status(),
                ))
            });
        })
}

/// The Hub needs `APP_KEY` to read and write every stored secret, so it does not start without
/// a valid one.
pub fn check_key() -> laravel::Result<()> {
    laravel::crypt::encrypt_string("")
        .map(|_| ())
        .map_err(|err| laravel::Error::msg(format!("APP_KEY: {err}")))
}

/// Applies the Hub schema before the serving application starts. It also checks the nodes' addresses against the WireGuard
/// network, which has to be configured.
pub async fn migrate() -> laravel::Result<()> {
    migrate_pending().await?;
    // The core migration may already be recorded even when an extension migration just ran.
    crate::db::transaction(async |tx| schema_migration::migrate(tx).await).await?;
    crate::db::kept_access::take_in().await
}

/// Applies only the migrations that the database has not recorded. One whose nodes have identities needs no WireGuard network
/// for that, and keeps every address it holds.
pub async fn migrate_pending() -> laravel::Result<()> {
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
