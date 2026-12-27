//! The Orbit Hub binary, `orbit-hub`.

// The MCP input schemas generated from `docs/openapi.json` are `json!` literals; `node:update`'s nests past the default.
#![recursion_limit = "256"]
#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::dbg_macro,
        clippy::todo,
        clippy::undocumented_unsafe_blocks,
        clippy::panic_in_result_fn
    )
)]

use orbit_hub_core::access;
mod api;
mod app;
use orbit_hub_core::bootstrap;
#[cfg(test)]
use orbit_hub_core::bus;
use orbit_hub_core::conn_relay;
use orbit_hub_core::converge;
use orbit_hub_core::db;
mod extension_host;
mod extensions;
mod hub_backup;
mod hub_release;
mod hub_rename;
mod hub_restore;
use orbit_hub_core::lan;
use orbit_hub_core::locks;
use orbit_hub_core::managed;
use orbit_hub_projects::github;
mod mcp;
mod node_maintenance;
use orbit_hub_core::objects;
use orbit_hub_core::{AppState, Config};
mod operations;
mod provider_check;
mod provider_rollout;
use orbit_hub_core::pki;
use orbit_hub_core::power_notices;
use orbit_hub_core::presence;
#[cfg(test)]
use orbit_hub_core::presets;
use orbit_hub_core::realtime;
#[cfg(test)]
use orbit_hub_core::redact;
use orbit_hub_core::release_alerts;
use orbit_hub_schedules::schedule_runs;
mod task_publish;
use orbit_hub_nodes::vpn;
use orbit_hub_websockets::websocket_apps;

#[cfg(test)]
#[path = "../tests/support/analytics.rs"]
mod analytics_tests;
#[cfg(test)]
#[path = "../tests/support/live_bus.rs"]
mod live_bus;
#[cfg(test)]
#[path = "../tests/support/metrics.rs"]
mod metrics_tests;
#[cfg(test)]
#[path = "../tests/support/private_https.rs"]
mod private_https;

#[cfg(test)]
#[path = "../tests/support/vault.rs"]
mod vault_tests;

use std::process::ExitCode;

use anyhow::Context;

fn main() -> ExitCode {
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--version")) {
        println!("orbit-hub {}", hub_release::VERSION);
        return ExitCode::SUCCESS;
    }
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new(hub_release::SWAP_ARG)) {
        return match std::env::args_os().nth(2) {
            Some(plan) => hub_release::run_helper(std::path::Path::new(&plan)),
            None => ExitCode::FAILURE,
        };
    }
    // `orbit-hub hub-restore` recreates the Hub database on a new host from an encrypted
    // backup. It needs no database, Hub configuration or message bus, so it runs before all of them.
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new(hub_restore::COMMAND)) {
        return hub_restore::main(std::env::args_os().skip(2).collect());
    }
    if let Some(name) = std::env::args_os().nth(1)
        && let Some(command) = offline_command(&name)
    {
        let db_path = std::env::var_os("ORBIT_DB").unwrap_or_else(|| "orbit.db".into());
        return match run_offline_command(
            command,
            db_path.as_ref(),
            std::env::args_os().skip(2).collect(),
        ) {
            Ok(output) => {
                print!("{output}");
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("orbit-hub: {error:#}");
                ExitCode::FAILURE
            }
        };
    }
    // `orbit-hub hub-rename` moves the serving node from `gateway` to `hub`, on the Hub's own host.
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new(hub_rename::COMMAND)) {
        return hub_rename::main(&std::env::args().skip(2).collect::<Vec<_>>());
    }
    // `orbit-hub bus-config` prints a config for the message bus that runs beside the Hub, its private key in it.
    if std::env::args().nth(1).as_deref() == Some("bus-config") {
        return match bus_config() {
            Ok(config) => {
                println!("{}", config.as_str());
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("orbit-hub: {err:#}");
                ExitCode::FAILURE
            }
        };
    }
    // `orbit-hub fleet-ca <generate|import|show>` manages the Fleet Root CA in ORBIT_DB.
    if std::env::args().nth(1).as_deref() == Some("fleet-ca") {
        return match fleet_ca(std::env::args().skip(2).collect()) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("orbit-hub: {err:#}");
                ExitCode::FAILURE
            }
        };
    }
    // `orbit-hub actions-preflight` reads the installed GitHub App's Actions and webhook grant once, read-only.
    if std::env::args().nth(1).as_deref() == Some("actions-preflight") {
        return match actions_preflight(std::env::args().skip(2).collect()) {
            Ok(report) => {
                print!("{}", report.render());
                if report.passed() {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::FAILURE
                }
            }
            Err(err) => {
                eprintln!("orbit-hub: {err:#}");
                ExitCode::FAILURE
            }
        };
    }
    let (config, release_source, asset_origin) = match Config::from_env().and_then(|c| {
        let source = hub_release::source_from_env()?;
        let asset_origin = orbit_hub_core::state::hub_var("ORBIT_HUB_RELEASE_URL")
            .ok()
            .map(|origin| orbit_hub_core::release_assets::AssetOrigin::parse(&origin))
            .transpose()?;
        c.validate()?;
        Ok((c, source, asset_origin))
    }) {
        Ok(config) => config,
        Err(err) => {
            eprintln!("orbit-hub: {err:#}");
            return ExitCode::FAILURE;
        }
    };
    match app::serve(config, release_source, asset_origin) {
        Ok(app) => app.run(),
        Err(err) => {
            eprintln!("orbit-hub: {err}");
            ExitCode::FAILURE
        }
    }
}

fn offline_command(name: &std::ffi::OsStr) -> Option<orbit_extension::OfflineCommand> {
    extensions::registry()
        .iter()
        .filter_map(orbit_extension::Extension::offline_command)
        .find(|command| name == command.name)
}

fn run_offline_command(
    command: orbit_extension::OfflineCommand,
    db_path: &std::path::Path,
    args: Vec<std::ffi::OsString>,
) -> anyhow::Result<String> {
    let app = app::offline_tool(db_path, args.iter().any(|arg| arg == "--dry-run"));
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(
            app.scope(async move || (command.run)(laravel::db::default_connection()?, args).await),
        )
        .map_err(|error| anyhow::anyhow!("{error}"))
}

#[test]
fn import_documents_dispatches_offline_through_the_extension_registry() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("missing.sqlite");
    let command = || offline_command(std::ffi::OsStr::new("import-documents")).unwrap();
    let help = run_offline_command(command(), &db_path, vec!["--help".into()]).unwrap();
    for arg in ["--source-db", "--manifest", "--dry-run"] {
        assert!(help.contains(arg));
    }
    let error = run_offline_command(command(), &db_path, vec!["--dry-run".into()]).unwrap_err();
    assert!(error.to_string().contains("--source-db"));
    assert!(!db_path.exists());
}

const FLEET_CA_USAGE: &str = "usage: orbit-hub fleet-ca generate [--replace]
       orbit-hub fleet-ca import <root.crt> <root.key> [--replace]
       orbit-hub fleet-ca show";

/// `fleet-ca generate`, `fleet-ca import <certificate file> <key file>` (each with `--replace` to replace a stored root)
/// and `fleet-ca show`. Each prints the root's public facts as one JSON line ([`pki::Summary`]); nothing prints the key.
fn fleet_ca(args: Vec<String>) -> anyhow::Result<()> {
    let replace = args.iter().any(|a| a == "--replace");
    let rest: Vec<&str> = args
        .iter()
        .map(String::as_str)
        .filter(|a| *a != "--replace")
        .collect();
    let db_path = std::env::var("ORBIT_DB").unwrap_or_else(|_| "orbit.db".into());
    orbit_hub_core::state::refuse_competing_database(db_path.as_ref())?;
    let app = app::tool(&db_path, Some(access::WireGuardNetwork::from_env()?));
    let run = |work: std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Option<pki::Summary>, pki::Error>>>,
    >| {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(app.scope(async move || {
                app::check_key()?;
                app::migrate().await?;
                work.await.map_err(|e| laravel::Error::msg(e.to_string()))
            }))
            .map_err(|err| anyhow::anyhow!("{err}"))
    };
    let summary = match rest.as_slice() {
        ["generate"] => run(Box::pin(
            async move { pki::generate(replace).await.map(Some) },
        ))?,
        ["import", certificate, key] => {
            let certificate = std::fs::read_to_string(certificate)
                .with_context(|| format!("read {certificate}"))?;
            let key = zeroize::Zeroizing::new(
                std::fs::read_to_string(key).with_context(|| format!("read {key}"))?,
            );
            run(Box::pin(async move {
                pki::import(&certificate, &key, replace).await.map(Some)
            }))?
        }
        ["show"] if !replace => run(Box::pin(pki::summary()))?,
        _ => anyhow::bail!(FLEET_CA_USAGE),
    };
    match summary {
        Some(summary) => println!("{}", serde_json::to_string(&summary)?),
        None => anyhow::bail!("no Fleet Root CA yet: `orbit-hub fleet-ca generate` makes one"),
    }
    Ok(())
}

/// `actions-preflight --installation <id> --repository <id> --name <owner/name>`: the one-off, read-only check that the
/// stored GitHub App can read the source's Actions runs and jobs and one of its webhook deliveries. It opens the
/// Hub's database read-only (`ORBIT_DB`, the App key decrypted with `APP_KEY`), so it stores nothing.
fn actions_preflight(args: Vec<String>) -> anyhow::Result<github::actions::preflight::Report> {
    use github::actions::preflight;
    let expected = preflight::Expected::parse(&args).map_err(|usage| anyhow::anyhow!(usage))?;
    let api = std::env::var("ORBIT_GITHUB_API_URL")
        .unwrap_or_else(|_| orbit_hub_core::state::DEFAULT_GITHUB_API.to_owned());
    anyhow::ensure!(
        api.starts_with("https://") && !api.contains(|c: char| c.is_whitespace() || c.is_control()),
        "ORBIT_GITHUB_API_URL must be an https URL"
    );
    let db_path = std::env::var_os("ORBIT_DB").unwrap_or_else(|| "orbit.db".into());
    let db_path = std::path::Path::new(&db_path);
    anyhow::ensure!(db_path.exists(), "no Hub database at ORBIT_DB");
    let app = app::offline_tool(db_path, true);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(app.scope(async move || {
            app::check_key()?;
            Ok::<_, laravel::Error>(preflight::run(&api, &expected).await)
        }))
        .map_err(|err| anyhow::anyhow!("{err}"))
}

/// `bus-config`: a new config for `orbit-bus` at the Hub's own address (`ORBIT_SERVING_NODE`, `ORBIT_SERVING_ADDRESS`), as
/// JSON, under the Fleet Root CA in `ORBIT_DB`, which it makes when there is none yet. It never upgrades a database that
/// exists, because an older Hub may serve from it. Only a bus that runs beside the Hub before a node holds the `bus` role
/// needs it: the holder gets its config in its orders ([`orbit_hub_core::bus_role`]).
fn bus_config() -> anyhow::Result<zeroize::Zeroizing<String>> {
    let network = access::WireGuardNetwork::from_env()?;
    let serving = orbit_hub_core::state::Serving::from_env(network)?
        .context("ORBIT_SERVING_NODE and ORBIT_SERVING_ADDRESS are required")?;
    let db_path = std::env::var("ORBIT_DB").unwrap_or_else(|_| "orbit.db".into());
    orbit_hub_core::state::refuse_competing_database(db_path.as_ref())?;
    let new = !std::path::Path::new(&db_path).exists();
    let app = app::tool(&db_path, Some(network));
    let config = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(app.scope(async move || {
            app::check_key()?;
            if new {
                app::migrate().await?;
            }
            orbit_hub_core::bus_role::server(&serving.node, serving.address, chrono::Utc::now())
                .await
                .map_err(|error| laravel::Error::msg(error.to_string()))
        }))
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    Ok(zeroize::Zeroizing::new(serde_json::to_string(&config)?))
}

#[cfg(test)]
mod core_tests;
