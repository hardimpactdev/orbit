//! The Orbit Gateway binary.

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

use orbit_gateway_core::access;
mod api;
mod app;
use orbit_gateway_core::bootstrap;
#[cfg(test)]
use orbit_gateway_core::bus;
use orbit_gateway_core::conn_relay;
use orbit_gateway_core::converge;
use orbit_gateway_core::db;
mod extension_host;
mod extensions;
mod gateway_release;
use orbit_gateway_projects::github;
mod import;
use orbit_gateway_core::lan;
use orbit_gateway_core::locks;
mod mcp;
mod node_maintenance;
mod vpn_cli;
use orbit_gateway_core::{AppState, Config};
mod model_forwarder;
use orbit_gateway_core::nats_auth;
use orbit_gateway_core::nats_config;
use orbit_gateway_core::objects;
mod operations;
use orbit_gateway_core::pki;
use orbit_gateway_core::power_notices;
use orbit_gateway_core::presence;
#[cfg(test)]
use orbit_gateway_core::presets;
mod project_import;
mod services_import;
use orbit_gateway_core::realtime;
#[cfg(test)]
use orbit_gateway_core::redact;
#[cfg(test)]
use orbit_gateway_core::release_alerts;
use orbit_gateway_schedules::schedule_runs;
mod task_publish;
use orbit_gateway_nodes::vpn;
use orbit_gateway_websockets::websocket_apps;

#[cfg(test)]
#[path = "../tests/support/analytics.rs"]
mod analytics_tests;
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
        println!("orbit-gateway {}", gateway_release::VERSION);
        return ExitCode::SUCCESS;
    }
    if std::env::args_os().nth(1).as_deref()
        == Some(std::ffi::OsStr::new(gateway_release::SWAP_ARG))
    {
        return match std::env::args_os().nth(2) {
            Some(plan) => gateway_release::run_helper(std::path::Path::new(&plan)),
            None => ExitCode::FAILURE,
        };
    }
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("import")) {
        return project_import::run();
    }
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("vpn:import")) {
        return vpn_cli::run();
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
                eprintln!("orbit-gateway: {error:#}");
                ExitCode::FAILURE
            }
        };
    }
    // `orbit-gateway nats-config` renders NATS authorization and the optional WSS listener.
    if std::env::args().nth(1).as_deref() == Some("nats-config") {
        return match nats_config::from_env(app::tool) {
            Ok(config) => {
                print!("{config}");
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("orbit-gateway: {err:#}");
                ExitCode::FAILURE
            }
        };
    }
    // `orbit-gateway import-project-instructions <url>` copies each Project's agent instructions
    // from the Orbit Gateway at <url> (read calls only) into ORBIT_DB, and prints one JSON line
    // per source Project.
    if std::env::args().nth(1).as_deref() == Some("import-project-instructions") {
        return match import_project_instructions() {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("orbit-gateway: {err:#}");
                ExitCode::FAILURE
            }
        };
    }
    // `orbit-gateway import-services <manifest.json> [--dry-run]` registers existing production
    // database servers, connections, users, and node Processes in ORBIT_DB without restarting containers.
    if std::env::args().nth(1).as_deref() == Some("import-services") {
        return match services_import::run(std::env::args().skip(2).collect()) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("orbit-gateway: {err:#}");
                ExitCode::FAILURE
            }
        };
    }
    // `orbit-gateway fleet-ca <generate|import|show>` manages the Fleet Root CA in ORBIT_DB.
    if std::env::args().nth(1).as_deref() == Some("fleet-ca") {
        return match fleet_ca(std::env::args().skip(2).collect()) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("orbit-gateway: {err:#}");
                ExitCode::FAILURE
            }
        };
    }
    // `orbit-gateway import-services <manifest.json> [--dry-run]` performs the one-time offline
    // registration of pre-existing `services` DB servers, connections, users, and Processes.
    if std::env::args().nth(1).as_deref() == Some("import-services") {
        return match services_import::run(std::env::args().skip(2).collect()) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("orbit-gateway: {err:#}");
                ExitCode::FAILURE
            }
        };
    }
    let (config, release_source, asset_origin) = match Config::from_env().and_then(|c| {
        let source = gateway_release::source_from_env()?;
        let asset_origin = std::env::var("ORBIT_GATEWAY_RELEASE_URL")
            .ok()
            .map(|origin| orbit_gateway_core::release_assets::AssetOrigin::parse(&origin))
            .transpose()?;
        c.validate()?;
        Ok((c, source, asset_origin))
    }) {
        Ok(config) => config,
        Err(err) => {
            eprintln!("orbit-gateway: {err:#}");
            return ExitCode::FAILURE;
        }
    };
    match app::serve(config, release_source, asset_origin) {
        Ok(app) => app.run(),
        Err(err) => {
            eprintln!("orbit-gateway: {err}");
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

fn import_project_instructions() -> anyhow::Result<()> {
    let source = std::env::args()
        .nth(2)
        .context("usage: orbit-gateway import-project-instructions <source Gateway URL>")?;
    anyhow::ensure!(
        source.starts_with("https://") || source.starts_with("http://"),
        "the source Gateway URL must be an http or https URL"
    );
    let db_path = std::env::var("ORBIT_DB").unwrap_or_else(|_| "orbit.db".into());
    let app = app::tool(&db_path, None);
    let reports = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(app.scope(async || {
            app::check_key()?;
            import::project_instructions(&source).await
        }))
        .map_err(|err| anyhow::anyhow!("{err}"))?;
    for report in reports {
        println!("{}", serde_json::to_string(&report)?);
    }
    Ok(())
}

const FLEET_CA_USAGE: &str = "usage: orbit-gateway fleet-ca generate [--replace]
       orbit-gateway fleet-ca import <root.crt> <root.key> [--replace]
       orbit-gateway fleet-ca show";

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
        None => anyhow::bail!("no Fleet Root CA yet: `orbit-gateway fleet-ca generate` makes one"),
    }
    Ok(())
}

#[cfg(test)]
mod core_tests;
