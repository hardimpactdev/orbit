//! The laravel application: environment, SQLite, middleware, routes and the services the Gateway
//! serves with.

use std::sync::Arc;

use laravel::Application;
use laravel::config::Env;
use laravel::foundation::ApplicationBuilder;
use laravel::http::middleware::{
    ConvertEmptyStringsToNull, HandleCors, SpoofMethods, TrimStrings, TrustHosts,
};

use crate::{AppState, Config, api, heartbeats, operations};

/// The encryption settings, the only variables laravel-rust reads from the process. laravel-rust
/// also reads Laravel's names (`DB_*`, `LOG_CHANNEL`, `QUEUE_CONNECTION`) with its own allowed
/// values, so everything else is configured here from `ORBIT_*`.
const PASSED_THROUGH: [&str; 3] = ["APP_KEY", "APP_CIPHER", "APP_PREVIOUS_KEYS"];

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

/// The application without services: configuration, middleware and routes. `listen` is
/// `ORBIT_LISTEN`, already checked by [`listen_address`].
pub fn configure(listen: &str, env: Env) -> ApplicationBuilder {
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

/// The serving Gateway: the application, the state it shares, resumed Operations and the
/// heartbeat listener.
pub fn serve(config: Config) -> ApplicationBuilder {
    let env = Env::from_iter(
        PASSED_THROUGH
            .into_iter()
            .filter_map(|name| std::env::var(name).ok().map(|value| (name, value))),
    );
    let listen = config.listen.clone();
    let config = Arc::new(config);
    configure(&listen, env)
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
            let state = app.resolve::<AppState>().await?;
            operations::resume(&state)
                .map_err(|err| laravel::Error::msg(format!("resume operations: {err:#}")))?;
            let heartbeats = (*state).clone();
            tokio::spawn(async move {
                // The Gateway cannot work without heartbeats; systemd restarts it.
                if let Err(err) = heartbeats::run(heartbeats).await {
                    tracing::error!(%err, "heartbeat listener ended");
                }
                std::process::exit(1);
            });
            tracing::info!(subjects = %state.subject_prefix, "orbit-gateway started");
            Ok(())
        })
}
