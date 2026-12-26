//! Common Gateway application and SQLite setup.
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
use std::time::Duration;

laravel::db::migrations!(fn gateway_migrations = "database/migrations");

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
/// Adds the optional GitHub App webhook subscription observation.
pub const ADD_WEBHOOK_EVENTS: &str = "ALTER TABLE github_app ADD COLUMN webhook_events TEXT";

/// Fleet history kept across an explicit Hub database restore, as a database from before
/// `2026_12_26_120000_hub_release_names` holds it. That migration names it `hub_fleet_rollout`.
pub const CREATE_FLEET_ROLLOUT: &str = "CREATE TABLE IF NOT EXISTS gateway_fleet_rollout (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    last_rolled_out_gateway_sha TEXT,
    last_rolled_out_agent_sha TEXT,
    latest TEXT
);";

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
pub fn sqlite(path: &str) -> ConnectionConfig {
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

pub fn migrations() -> laravel::db::Migrations {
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
            config.set(crate::access::TrustedProxies::default());
            config.set(crate::access::HubHosts::default());
            #[cfg(any(test, feature = "test-fixtures"))]
            config.set(crate::access::WireGuardNetwork::testing());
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
            // Gateway's envelope too, never an HTML page.
            errors.respond(|response, _error, _request| {
                laravel::http::IntoResponse::into_response(api::ApiError::from_status(
                    response.status(),
                ))
            });
        })
}

/// The Gateway needs `APP_KEY` to read and write every stored secret, so it does not start without
/// a valid one.
pub fn check_key() -> laravel::Result<()> {
    laravel::crypt::encrypt_string("")
        .map(|_| ())
        .map_err(|err| laravel::Error::msg(format!("APP_KEY: {err}")))
}

/// Applies the Gateway schema before the serving application starts.
pub async fn migrate() -> laravel::Result<()> {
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
