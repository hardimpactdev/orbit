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
use orbit_hub_core::bulk;
#[cfg(test)]
use orbit_hub_core::bus_link;
use orbit_hub_core::nats_auth;
use orbit_hub_core::nats_config;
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
#[path = "../../hub-core/tests/support/live_bus.rs"]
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

use std::ffi::OsString;
use std::process::ExitCode;

use anyhow::Context;

const UNKNOWN_COMMAND: &str = "unknown command: the first argument is not an orbit-hub command (not shown, it may hold a secret)";

/// What one `orbit-hub` command line asks for.
#[derive(Debug)]
enum Command {
    /// Boots the application, which migrates the database, and serves.
    Serve,
    Version,
    ReleaseSwap,
    HubRestore,
    HubRename,
    NatsConfig,
    BusConfig,
    FleetCa,
    ActionsPreflight,
    BrokerProbe,
    BrokerAdopt,
    BrokerUnadopt,
    /// A maintenance subcommand an extension registered.
    Offline(orbit_extension::OfflineCommand),
}

impl Command {
    /// Names the command of `args`, the command line after the program name. Anything unknown is refused here: the
    /// framework reads its arguments only after it has booted the application, so after the migrations. A refusal is a
    /// fixed text: the argument may be a misplaced `ORBIT_NATS_SEED=...`, and service logs keep stderr.
    fn parse(args: &[OsString]) -> Result<Self, &'static str> {
        let Some((name, rest)) = args.split_first() else {
            return Ok(Self::Serve);
        };
        Ok(match name.to_str() {
            Some("serve") if rest.is_empty() => Self::Serve,
            Some("serve") => return Err("serve takes no arguments"),
            Some("--version") => Self::Version,
            Some(hub_release::SWAP_ARG) => Self::ReleaseSwap,
            Some(hub_restore::COMMAND) => Self::HubRestore,
            Some(hub_rename::COMMAND) => Self::HubRename,
            Some("nats-config") => Self::NatsConfig,
            Some("bus-config") if rest.is_empty() => Self::BusConfig,
            Some("bus-config") => return Err("bus-config takes no arguments"),
            Some("fleet-ca") => Self::FleetCa,
            Some("actions-preflight") => Self::ActionsPreflight,
            Some("broker-probe") => Self::BrokerProbe,
            Some(broker_adopt::ADOPT) => Self::BrokerAdopt,
            Some(broker_adopt::UNADOPT) => Self::BrokerUnadopt,
            _ => match offline_command(name) {
                Some(command) => Self::Offline(command),
                None => return Err(UNKNOWN_COMMAND),
            },
        })
    }
}

fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let command = match Command::parse(&args) {
        Ok(command) => command,
        Err(err) => {
            eprintln!("orbit-hub: {err}");
            return ExitCode::from(2);
        }
    };
    match command {
        Command::Serve => serve(),
        Command::Version => {
            println!("orbit-hub {}", hub_release::VERSION);
            ExitCode::SUCCESS
        }
        Command::ReleaseSwap => match args.get(1) {
            Some(plan) => hub_release::run_helper(std::path::Path::new(plan)),
            None => ExitCode::FAILURE,
        },
        // `orbit-hub hub-restore` recreates the Hub database on a new host from an encrypted
        // backup. It needs no database, Hub configuration or NATS, so it runs before all of them.
        Command::HubRestore => hub_restore::main(args[1..].to_vec()),
        Command::Offline(command) => {
            let db_path = std::env::var_os("ORBIT_DB").unwrap_or_else(|| "orbit.db".into());
            match run_offline_command(command, db_path.as_ref(), args[1..].to_vec()) {
                Ok(output) => {
                    print!("{output}");
                    ExitCode::SUCCESS
                }
                Err(error) => {
                    eprintln!("orbit-hub: {error:#}");
                    ExitCode::FAILURE
                }
            }
        }
        // `orbit-hub hub-rename` moves the serving node from `gateway` to `hub` and rotates the Hub's NATS user, on the Hub's
        // own host.
        Command::HubRename => hub_rename::main(&std::env::args().skip(2).collect::<Vec<_>>()),
        // `orbit-hub nats-config` renders NATS authorization and the optional WSS listener.
        Command::NatsConfig => match nats_config::from_env(app::tool, app::offline_tool) {
            Ok(config) => {
                print!("{config}");
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("orbit-hub: {err:#}");
                ExitCode::FAILURE
            }
        },
        // `orbit-hub bus-config` prints a config for the message bus that runs beside the Hub, its private key in it.
        Command::BusConfig => match bus_config() {
            Ok(config) => {
                println!("{}", config.as_str());
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("orbit-hub: {err:#}");
                ExitCode::FAILURE
            }
        },
        // `orbit-hub fleet-ca <generate|import|show>` manages the Fleet Root CA in ORBIT_DB.
        Command::FleetCa => match fleet_ca(std::env::args().skip(2).collect()) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("orbit-hub: {err:#}");
                ExitCode::FAILURE
            }
        },
        // `orbit-hub actions-preflight` reads the installed GitHub App's Actions and webhook grant once, read-only.
        Command::ActionsPreflight => match actions_preflight(std::env::args().skip(2).collect()) {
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
        },
        // `orbit-hub broker-probe` checks an installed NATS broker read-only; it starts no worker and writes nothing.
        Command::BrokerProbe => match broker_probe(std::env::args().skip(2).collect()) {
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
        },
        // `orbit-hub broker-adopt` records an installed broker the probe verified, in place: it never changes the broker.
        Command::BrokerAdopt => {
            match broker_adopt::adopt(&std::env::args().skip(2).collect::<Vec<_>>()) {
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
            }
        }
        // `orbit-hub broker-unadopt` undoes that record when nothing changed since; the broker stays as it is.
        Command::BrokerUnadopt => {
            match broker_adopt::unadopt(&std::env::args().skip(2).collect::<Vec<_>>()) {
                Ok(line) => {
                    print!("{line}");
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("orbit-hub: {err:#}");
                    ExitCode::FAILURE
                }
            }
        }
    }
}

/// Boots the application and serves until the process is told to stop.
fn serve() -> ExitCode {
    let (config, release_source, asset_origin) = match Config::from_env().and_then(|c| {
        let source = hub_release::source_from_env()?;
        // A host that has not moved its settings yet still names the origin under the Hub's former name. Only a
        // setting that is absent means no origin: one that cannot be read would silently disable the Agent assets.
        let asset_origin = match orbit_hub_core::state::hub_var("ORBIT_HUB_RELEASE_URL") {
            Ok(origin) => Some(orbit_hub_core::release_assets::AssetOrigin::parse(&origin)?),
            Err(std::env::VarError::NotPresent) => None,
            Err(std::env::VarError::NotUnicode(_)) => anyhow::bail!(
                "the release origin (ORBIT_HUB_RELEASE_URL, or its former name) must be UTF-8"
            ),
        };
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

#[test]
fn every_known_command_line_is_accepted() {
    let parse = |args: &[&str]| {
        let args: Vec<OsString> = args.iter().map(OsString::from).collect();
        Command::parse(&args).unwrap_or_else(|err| panic!("{args:?}: {err}"))
    };
    assert!(matches!(parse(&[]), Command::Serve));
    assert!(matches!(parse(&["serve"]), Command::Serve));
    assert!(matches!(parse(&["--version"]), Command::Version));
    assert!(matches!(
        parse(&["release-swap", "plan.json"]),
        Command::ReleaseSwap
    ));
    assert!(matches!(parse(&["hub-restore"]), Command::HubRestore));
    assert!(matches!(
        parse(&["hub-rename", "check"]),
        Command::HubRename
    ));
    assert!(matches!(parse(&["nats-config"]), Command::NatsConfig));
    assert!(matches!(parse(&["bus-config"]), Command::BusConfig));
    assert!(matches!(parse(&["fleet-ca", "show"]), Command::FleetCa));
    assert!(matches!(
        parse(&["actions-preflight"]),
        Command::ActionsPreflight
    ));
    assert!(matches!(parse(&["broker-probe"]), Command::BrokerProbe));
    assert!(matches!(parse(&["broker-adopt"]), Command::BrokerAdopt));
    assert!(matches!(parse(&["broker-unadopt"]), Command::BrokerUnadopt));

    let offline: Vec<&str> = extensions::registry()
        .iter()
        .filter_map(orbit_extension::Extension::offline_command)
        .map(|command| command.name)
        .collect();
    for name in ["import-documents", "ai-router-models"] {
        assert!(offline.contains(&name), "{name} is not registered");
    }
    for name in offline {
        assert!(
            matches!(parse(&[name, "--dry-run"]), Command::Offline(command) if command.name == name)
        );
    }
}

#[test]
fn unknown_command_lines_are_refused() {
    use std::os::unix::ffi::OsStringExt as _;

    for name in [
        "",
        "nats-confg",
        "Serve",
        "--help",
        "--port",
        "migrate",
        "route:list",
        "key:generate",
    ] {
        assert_eq!(
            Command::parse(&[name.into()]).unwrap_err(),
            UNKNOWN_COMMAND,
            "{name:?}"
        );
    }
    // A known name with a stray byte is not that name.
    let error = Command::parse(&[OsString::from_vec(b"serve\xff".to_vec())]).unwrap_err();
    assert_eq!(error, UNKNOWN_COMMAND);
    // The framework would refuse this one too, but only after the migrations.
    let error = Command::parse(&["serve".into(), "--bogus".into()]).unwrap_err();
    assert_eq!(error, "serve takes no arguments");
    let error = Command::parse(&["bus-config".into(), "--bogus".into()]).unwrap_err();
    assert_eq!(error, "bus-config takes no arguments");
}

/// `bus-config`: a new config for the `orbit-bus` that runs beside the Hub, at the Hub's own address (`ORBIT_SERVING_NODE`,
/// `ORBIT_SERVING_ADDRESS`), as JSON.
fn bus_config() -> anyhow::Result<zeroize::Zeroizing<String>> {
    let network = access::WireGuardNetwork::from_env()?;
    let serving = orbit_hub_core::state::Serving::from_env(network)?
        .context("ORBIT_SERVING_NODE and ORBIT_SERVING_ADDRESS are required")?;
    let db_path = std::env::var("ORBIT_DB").unwrap_or_else(|_| "orbit.db".into());
    orbit_hub_core::state::refuse_competing_database(db_path.as_ref())?;
    let app = app::tool(&db_path, Some(network));
    bus_config_in(app, &serving, db_path.as_ref())
}

/// The config under the Fleet Root CA in the database at `db_path`, which gets one when it has none. The Hub's own node holds
/// the `bus` role from then on. The database stays at the schema it has: the Hub that serves from it owns that, and only one
/// that knows the role has the index that keeps it on one node.
fn bus_config_in(
    app: laravel::Application,
    serving: &orbit_hub_core::state::Serving,
    db_path: &std::path::Path,
) -> anyhow::Result<zeroize::Zeroizing<String>> {
    anyhow::ensure!(
        orbit_hub_core::bus_role::knows_role(db_path),
        "the Hub's database does not know the bus role yet: start this Hub release once first"
    );
    let config = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(app.scope(async move || {
            app::check_key()?;
            let now = chrono::Utc::now();
            let config = orbit_hub_core::bus_role::server(&serving.node, serving.address, now)
                .await
                .map_err(|error| laravel::Error::msg(error.to_string()))?;
            orbit_hub_core::bus_role::hold_beside_hub(&serving.node, now)
                .await
                .map_err(laravel::Error::msg)?;
            Ok::<_, laravel::Error>(config)
        }))
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    Ok(zeroize::Zeroizing::new(serde_json::to_string(&config)?))
}

/// `bus-config` leaves the schema and an older or missing database alone, and gives the Hub's own agentless node the role.
#[test]
fn bus_config_prints_a_config_without_upgrading_the_database() {
    use laravel::crypt::{Cipher, Encrypter};

    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("hub.db");
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let serving = orbit_hub_core::state::Serving {
        node: "hub".into(),
        address: "10.44.0.1".parse().unwrap(),
    };
    let tool = || {
        app::testing_on(
            &db_path,
            &key,
            bus::fake::Agent::new(|_, _| Ok(serde_json::Value::Null)),
        )
    };

    let missing = dir.path().join("missing.db");
    let error = bus_config_in(tool(), &serving, &missing).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("start this Hub release once first"),
        "{error}"
    );
    assert!(!missing.exists());

    let run = |work: std::pin::Pin<Box<dyn std::future::Future<Output = laravel::Result<()>>>>| {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime
            .block_on(tool().scope(async move || work.await))
            .unwrap();
    };
    run(Box::pin(async {
        app::migrate().await?;
        db::insert_node("hub", "10.44.0.1", &[], chrono::Utc::now()).await?;
        db::return_node_to_agentless("hub").await?;
        Ok(())
    }));
    let schema = || -> i64 {
        rusqlite::Connection::open(&db_path)
            .unwrap()
            .query_row("SELECT COUNT(*) FROM migrations", [], |row| row.get(0))
            .unwrap()
    };
    let before = schema();
    let first = bus_config_in(tool(), &serving, &db_path).unwrap();
    let second = bus_config_in(tool(), &serving, &db_path).unwrap();
    assert_ne!(*first, *second, "each config has a key of its own");
    assert_eq!(schema(), before);
    let config: serde_json::Value = serde_json::from_str(&second).unwrap();
    assert_eq!(config["listen"], "10.44.0.1:4470");
    let fields: std::collections::BTreeSet<_> = config.as_object().unwrap().keys().collect();
    let fields: Vec<_> = fields.into_iter().collect();
    assert_eq!(
        fields,
        ["certificate", "key", "listen", "root"],
        "what orbit-bus reads"
    );
    assert!(config["key"].as_str().unwrap().contains("PRIVATE KEY"));
    run(Box::pin(async {
        let holders = db::node_settings::role_holders("bus").await?;
        assert_eq!(holders, [("hub".to_owned(), "active".to_owned())]);
        Ok(())
    }));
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
    let ready = orbit_hub_core::nats_config::holds_roots(db_path.as_ref());
    let run = |work: std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Option<pki::Summary>, pki::Error>>>,
    >| {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(app.scope(async move || {
                app::check_key()?;
                if !ready {
                    app::migrate().await?;
                }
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

/// `broker-probe --node <name> [--owner hub|external] [--ca <root.pem>]` or `broker-probe --legacy-colocated`: the
/// read-only installed-broker probe ([`orbit_hub_core::broker_probe`]). It reads `ORBIT_DB` read-only, the broker
/// URLs as the Hub resolves them, `ORBIT_NATS_SEED` for the Hub's nkey, `ORBIT_SUBJECT_PREFIX` and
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
