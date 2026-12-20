//! The Orbit Gateway binary.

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

use orbit_gateway_core::access;
mod api;
mod app;
mod broker_adopt;
use orbit_gateway_core::bootstrap;
#[cfg(test)]
use orbit_gateway_core::bus;
use orbit_gateway_core::conn_relay;
use orbit_gateway_core::converge;
use orbit_gateway_core::db;
mod extension_host;
mod extensions;
mod gateway_release;
mod hub_backup;
mod hub_restore;
use orbit_gateway_core::lan;
use orbit_gateway_core::locks;
use orbit_gateway_core::managed;
use orbit_gateway_projects::github;
mod mcp;
mod node_maintenance;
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
    // `orbit-gateway hub-restore` recreates the Hub database on a new host from an encrypted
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
                eprintln!("orbit-gateway: {error:#}");
                ExitCode::FAILURE
            }
        };
    }
    // `orbit-gateway nats-config` renders NATS authorization and the optional WSS listener.
    if std::env::args().nth(1).as_deref() == Some("nats-config") {
        return match nats_config::from_env(app::tool, app::offline_tool) {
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
    // `orbit-gateway actions-preflight` reads the installed GitHub App's Actions and webhook grant once, read-only.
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
                eprintln!("orbit-gateway: {err:#}");
                ExitCode::FAILURE
            }
        };
    }
    // `orbit-gateway release-promote --candidate <manifest> --evidence <evidence>` is the Hub's internal promotion
    // path: it verifies a CI release candidate, promotes it fenced on its predecessor and publishes CI's baseline.
    if std::env::args().nth(1).as_deref() == Some(RELEASE_PROMOTE) {
        return match release_promote(std::env::args().skip(2).collect()) {
            Ok(line) => {
                print!("{line}");
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("orbit-gateway: {err:#}");
                ExitCode::FAILURE
            }
        };
    }
    // `orbit-gateway broker-probe` checks an installed NATS broker read-only; it starts no worker and writes nothing.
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
                eprintln!("orbit-gateway: {err:#}");
                ExitCode::FAILURE
            }
        };
    }
    // `orbit-gateway broker-adopt` records an installed broker the probe verified, in place: it never changes the broker.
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
                eprintln!("orbit-gateway: {err:#}");
                ExitCode::FAILURE
            }
        };
    }
    // `orbit-gateway broker-unadopt` undoes that record when nothing changed since; the broker stays as it is.
    if std::env::args().nth(1).as_deref() == Some(broker_adopt::UNADOPT) {
        return match broker_adopt::unadopt(&std::env::args().skip(2).collect::<Vec<_>>()) {
            Ok(line) => {
                print!("{line}");
                ExitCode::SUCCESS
            }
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

/// `actions-preflight --installation <id> --repository <id> --name <owner/name>`: the one-off, read-only check that the
/// stored GitHub App can read the source's Actions runs and jobs and one of its webhook deliveries. It opens the
/// Gateway's database read-only (`ORBIT_DB`, the App key decrypted with `APP_KEY`), so it stores nothing.
fn actions_preflight(args: Vec<String>) -> anyhow::Result<github::actions::preflight::Report> {
    use github::actions::preflight;
    let expected = preflight::Expected::parse(&args).map_err(|usage| anyhow::anyhow!(usage))?;
    let api = std::env::var("ORBIT_GITHUB_API_URL")
        .unwrap_or_else(|_| orbit_gateway_core::state::DEFAULT_GITHUB_API.to_owned());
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

const RELEASE_PROMOTE: &str = "release-promote";
const RELEASE_PROMOTE_USAGE: &str =
    "usage: orbit-gateway release-promote --candidate <manifest.json> --evidence <evidence.json>";
/// The largest candidate or evidence file `release-promote` reads.
const RELEASE_PROMOTE_MAX_BYTES: u64 = 4 * 1024 * 1024;

/// `release-promote --candidate <manifest.json> --evidence <evidence.json>`: verifies the exact candidate bytes
/// against the Hub's active promotion and GitHub's facts, promotes them (a refusal leaves the active promotion as it
/// was) and publishes the promoted manifest asset, then `ORBIT_PROMOTED_RELEASE_SHA256`. It reads `ORBIT_DB`, the
/// GitHub App stored there, `ORBIT_GITHUB_API_URL` and the release repository settings the Gateway uses.
fn release_promote(args: Vec<String>) -> anyhow::Result<String> {
    use gateway_release::automation::promoted;

    let value = |flag: &str| {
        let at = args.iter().position(|a| a == flag)?;
        args.get(at + 1).filter(|v| !v.starts_with("--")).cloned()
    };
    let (Some(candidate), Some(evidence)) = (value("--candidate"), value("--evidence")) else {
        anyhow::bail!(RELEASE_PROMOTE_USAGE);
    };
    anyhow::ensure!(args.len() == 4, RELEASE_PROMOTE_USAGE);
    let read = |path: &str| -> anyhow::Result<Vec<u8>> {
        let size = std::fs::metadata(path)
            .with_context(|| format!("read {path}"))?
            .len();
        anyhow::ensure!(
            size <= RELEASE_PROMOTE_MAX_BYTES,
            "{path} is larger than 4 MiB"
        );
        std::fs::read(path).with_context(|| format!("read {path}"))
    };
    let (candidate, evidence) = (read(&candidate)?, read(&evidence)?);
    let api = std::env::var("ORBIT_GITHUB_API_URL")
        .unwrap_or_else(|_| orbit_gateway_core::state::DEFAULT_GITHUB_API.to_owned());
    anyhow::ensure!(
        api.starts_with("https://") && !api.contains(|c: char| c.is_whitespace() || c.is_control()),
        "ORBIT_GITHUB_API_URL must be an https URL"
    );
    let source = gateway_release::source_from_env()?;
    let db_path = std::env::var_os("ORBIT_DB").unwrap_or_else(|| "orbit.db".into());
    let db_path = std::path::Path::new(&db_path);
    anyhow::ensure!(db_path.exists(), "no Gateway database at ORBIT_DB");
    let app = app::offline_tool(db_path, false);
    let promoted = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(app.scope(async move || {
            app::check_key()?;
            Ok::<_, laravel::Error>(
                promoted::promote_candidate(
                    &api,
                    &source,
                    &candidate,
                    &evidence,
                    chrono::Utc::now(),
                )
                .await,
            )
        }))
        .map_err(|err| anyhow::anyhow!("{err}"))?
        .map_err(|err| anyhow::anyhow!("{err}"))?;
    Ok(promoted.render())
}

/// `broker-probe --node <name> [--owner hub|external] [--ca <root.pem>]` or `broker-probe --legacy-colocated`: the
/// read-only installed-broker probe ([`orbit_gateway_core::broker_probe`]). It reads `ORBIT_DB` read-only, the broker
/// URLs as the Gateway resolves them, `ORBIT_NATS_SEED` for the Gateway's nkey, `ORBIT_SUBJECT_PREFIX` and
/// `ORBIT_REALTIME_URL`, and connects with its own bounded client: no `Bus`, no migrations, no config render.
fn broker_probe(
    mut args: Vec<String>,
) -> anyhow::Result<(orbit_gateway_core::broker_probe::Report, Vec<String>)> {
    use orbit_gateway_core::broker_probe::{Inputs, Target, run};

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
    let keys = nats_auth::Keys::from_seed(&seed)?;
    let db_path =
        std::path::PathBuf::from(std::env::var_os("ORBIT_DB").unwrap_or_else(|| "orbit.db".into()));
    let broker = orbit_gateway_core::EffectiveBroker::resolve(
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
    let secrets = vec![seed.to_string(), keys.gateway_seed()];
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
