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
mod broker_adopt;
use orbit_hub_core::bootstrap;
#[cfg(test)]
use orbit_hub_core::bus;
use orbit_hub_core::conn_relay;
use orbit_hub_core::converge;
use orbit_hub_core::db;
mod extension_host;
mod extensions;
mod gateway_release;
mod hub_backup;
mod hub_rename;
mod hub_restore;
use orbit_hub_core::lan;
use orbit_hub_core::locks;
use orbit_hub_core::managed;
use orbit_hub_projects::github;
mod mcp;
mod node_maintenance;
use orbit_hub_core::{AppState, Config};
mod model_forwarder;
use orbit_hub_core::nats_auth;
use orbit_hub_core::nats_config;
use orbit_hub_core::objects;
mod operations;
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
        println!("orbit-hub {}", gateway_release::VERSION);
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
    // `orbit-hub hub-restore` recreates the Hub database on a new host from an encrypted
    // backup. It needs no database, Gateway configuration or NATS, so it runs before all of them.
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
    // `orbit-hub hub-rename` moves the serving node from `gateway` to `hub` and rotates the Hub's NATS user, on the Hub's
    // own host.
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new(hub_rename::COMMAND)) {
        return hub_rename::main(&std::env::args().skip(2).collect::<Vec<_>>());
    }
    // `orbit-hub nats-config` renders NATS authorization and the optional WSS listener.
    if std::env::args().nth(1).as_deref() == Some("nats-config") {
        return match nats_config::from_env(app::tool, app::offline_tool) {
            Ok(config) => {
                print!("{config}");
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
    // `orbit-hub bulk-relay-config` prints the private config file of a new `orbit-bulk-relay`.
    if std::env::args().nth(1).as_deref() == Some("bulk-relay-config") {
        return match bulk_relay_config() {
            Ok(config) => {
                println!("{config}");
                ExitCode::SUCCESS
            }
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
    // `orbit-hub broker-probe` checks an installed NATS broker read-only; it starts no worker and writes nothing.
    if std::env::args().nth(1).as_deref() == Some("broker-probe") {
        return match broker_probe(std::env::args().skip(2).collect()) {
            Ok((report, secrets)) => {
                print!("{}", report.render(&secrets));
                if report.passed {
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
    // `orbit-hub broker-adopt` records an installed broker the probe verified, in place: it never changes the broker.
    if std::env::args().nth(1).as_deref() == Some(broker_adopt::ADOPT) {
        return match broker_adopt::adopt(&std::env::args().skip(2).collect::<Vec<_>>()) {
            Ok(outcome) => {
                print!("{}", outcome.render());
                if outcome.adopted() {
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
    // `orbit-hub broker-unadopt` undoes that record when nothing changed since; the broker stays as it is.
    if std::env::args().nth(1).as_deref() == Some(broker_adopt::UNADOPT) {
        return match broker_adopt::unadopt(&std::env::args().skip(2).collect::<Vec<_>>()) {
            Ok(line) => {
                print!("{line}");
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("orbit-hub: {err:#}");
                ExitCode::FAILURE
            }
        };
    }
    let (config, release_source, asset_origin) = match Config::from_env().and_then(|c| {
        let source = gateway_release::source_from_env()?;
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

/// `bulk-relay-config`: a certificate and key for a bulk relay under the Fleet Root CA in ORBIT_DB, and the Hub's public
/// key, as one JSON line. It holds a private key: write it to a file only the relay reads. Run it again to renew the
/// certificate, which lasts a year.
fn bulk_relay_config() -> anyhow::Result<String> {
    let db_path = std::env::var("ORBIT_DB").unwrap_or_else(|_| "orbit.db".into());
    orbit_hub_core::state::refuse_competing_database(db_path.as_ref())?;
    let app = app::tool(&db_path, Some(access::WireGuardNetwork::from_env()?));
    let config = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(app.scope(async || {
            app::check_key()?;
            app::migrate().await?;
            orbit_hub_core::bulk::relay_config()
                .await
                .map_err(|e| laravel::Error::msg(format!("{e:#}")))
        }))
        .map_err(|err| anyhow::anyhow!("{err}"))?;
    Ok(config.to_string())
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
/// Gateway's database read-only (`ORBIT_DB`, the App key decrypted with `APP_KEY`), so it stores nothing.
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
    anyhow::ensure!(db_path.exists(), "no Gateway database at ORBIT_DB");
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

/// `broker-probe --node <name> [--owner hub|external] [--ca <root.pem>]` or `broker-probe --legacy-colocated`: the
/// read-only installed-broker probe ([`orbit_hub_core::broker_probe`]). It reads `ORBIT_DB` read-only, the broker
/// URLs as the Gateway resolves them, `ORBIT_NATS_SEED` for the Gateway's nkey, `ORBIT_SUBJECT_PREFIX` and
/// `ORBIT_REALTIME_URL`, and connects with its own bounded client: no `Bus`, no migrations, no config render.
fn broker_probe(
    mut args: Vec<String>,
) -> anyhow::Result<(orbit_hub_core::broker_probe::Report, Vec<String>)> {
    use orbit_hub_core::broker_probe::{Inputs, Target, run};

    let root_certificate = match args.iter().position(|a| a == "--ca") {
        Some(at) => {
            anyhow::ensure!(at + 1 < args.len(), Target::USAGE);
            let path = args.remove(at + 1);
            args.remove(at);
            Some(std::path::PathBuf::from(path))
        }
        None => None,
    };
    let target = Target::parse(&args).map_err(|usage| anyhow::anyhow!(usage))?;
    let seed = zeroize::Zeroizing::new(
        std::env::var("ORBIT_NATS_SEED").context("ORBIT_NATS_SEED is required")?,
    );
    let db_path =
        std::path::PathBuf::from(std::env::var_os("ORBIT_DB").unwrap_or_else(|| "orbit.db".into()));
    let keys = nats_auth::Keys::from_seed(&seed)?.in_phase(db::nats_user::read_stored(&db_path)?);
    let broker = orbit_hub_core::EffectiveBroker::resolve(
        &db_path,
        std::env::var("ORBIT_NATS_URL").ok(),
        std::env::var("ORBIT_AGENT_NATS_URL").ok(),
    )?;
    let subject_prefix = std::env::var("ORBIT_SUBJECT_PREFIX")
        .unwrap_or_else(|_| orbit_proto::DEFAULT_SUBJECT_PREFIX.to_owned());
    anyhow::ensure!(
        orbit_proto::is_subject_token(&subject_prefix),
        "ORBIT_SUBJECT_PREFIX must be a single NATS subject token"
    );
    let secrets = vec![seed.to_string(), keys.connect_seed()];
    let inputs = Inputs {
        db_path,
        broker,
        keys,
        subject_prefix,
        realtime_url: nats_config::realtime_url()?,
        root_certificate,
    };
    let report = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(run(&inputs, &target));
    Ok((report, secrets))
}

#[cfg(test)]
mod core_tests;
