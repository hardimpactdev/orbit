//! The Orbit node agent: one binary. `observer` reports node state and events; `executor` carries out actions.

mod credentials;
mod executor;
mod observer;

use anyhow::Context;
use chrono::{DateTime, Utc};
use orbit_proto::{
    DEFAULT_AGENT_UNIT, DEFAULT_NAME_PREFIX, DEFAULT_SUBJECT_PREFIX, is_name_prefix,
    is_subject_token, subject,
};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub struct Config {
    pub nats_url: String,
    /// `ORBIT_NATS_CREDENTIALS`: the file with the node's NATS nkey seed.
    pub nats_credentials: std::path::PathBuf,
    pub node: String,
    pub subject_prefix: String,
    pub agent_unit: String,
    pub roles: executor::roles::Settings,
}

impl Config {
    fn from_env() -> anyhow::Result<Self> {
        let var =
            |name: &str, default: &str| std::env::var(name).unwrap_or_else(|_| default.into());
        let port = |name: &str, default: u16| -> anyhow::Result<u16> {
            match std::env::var(name) {
                Ok(v) => v
                    .parse()
                    .ok()
                    .filter(|p| *p > 0)
                    .with_context(|| format!("{name} must be a port number")),
                Err(_) => Ok(default),
            }
        };
        let prefix = var("ORBIT_NAME_PREFIX", DEFAULT_NAME_PREFIX);
        Ok(Self {
            roles: executor::roles::Settings {
                http_port: port("ORBIT_HTTP_PORT", 80)?,
                https_port: port("ORBIT_HTTPS_PORT", 443)?,
                websocket_port: port("ORBIT_WEBSOCKET_PORT", 8790)?,
                postgres_port: port("ORBIT_POSTGRES_PORT", 5432)?,
                mailpit_smtp_port: port("ORBIT_MAILPIT_SMTP_PORT", 1025)?,
                mailpit_ui_port: port("ORBIT_MAILPIT_UI_PORT", 8025)?,
                state: format!("/var/lib/{prefix}/agent"),
                instance_proxy: std::env::var("ORBIT_INSTANCE_PROXY")
                    .ok()
                    .filter(|p| !p.is_empty()),
                agent: executor::roles::AgentBinary::current()
                    .context("read the running agent binary")?,
                prefix,
            },
            nats_url: var("ORBIT_NATS_URL", "nats://127.0.0.1:4222"),
            nats_credentials: std::env::var_os("ORBIT_NATS_CREDENTIALS")
                .context(
                    "ORBIT_NATS_CREDENTIALS is required: the file with the node's NATS nkey seed",
                )?
                .into(),
            node: std::env::var("ORBIT_NODE").context("ORBIT_NODE is required")?,
            subject_prefix: var("ORBIT_SUBJECT_PREFIX", DEFAULT_SUBJECT_PREFIX),
            agent_unit: var("ORBIT_AGENT_UNIT", DEFAULT_AGENT_UNIT),
        })
    }

    fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            is_subject_token(&self.node),
            "ORBIT_NODE must be a single NATS subject token"
        );
        anyhow::ensure!(
            is_subject_token(&self.subject_prefix),
            "ORBIT_SUBJECT_PREFIX must be a single NATS subject token"
        );
        anyhow::ensure!(
            is_name_prefix(&self.roles.prefix),
            "ORBIT_NAME_PREFIX must be 1-26 lowercase letters, digits or hyphens, starting with a letter"
        );
        anyhow::ensure!(
            !self.agent_unit.is_empty(),
            "ORBIT_AGENT_UNIT must not be empty"
        );
        Ok(())
    }
}

fn main() -> anyhow::Result<std::process::ExitCode> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    // The agent Tool's swap runs this binary in its own transient unit.
    let args: Vec<_> = std::env::args_os().collect();
    if let [_, mode, plan] = args.as_slice()
        && mode == executor::agent_install::SWAP_ARG
    {
        return Ok(executor::agent_install::swap::main(std::path::Path::new(
            plan,
        )));
    }
    tokio::runtime::Runtime::new()?.block_on(serve())?;
    Ok(std::process::ExitCode::SUCCESS)
}

async fn connect_nats(config: &Config) -> anyhow::Result<async_nats::Client> {
    // The node's own nkey; its NATS user may receive replies only under its own inbox prefix.
    async_nats::ConnectOptions::with_nkey(credentials::nats_seed(&config.nats_credentials)?)
        .custom_inbox_prefix(subject::inbox(&config.node))
        .name(format!("orbit-agent {}", config.node))
        .connect(&config.nats_url)
        .await
        .with_context(|| format!("connect to NATS at {}", config.nats_url))
}

/// Restores local node firewall rules from disk before anything that needs the network, then connects to NATS.
/// Keeping restore independent of NATS ensures deny rules take effect at boot even when NATS, the gateway node, or
/// WireGuard is unreachable.
async fn boot_connect<F, Fut>(
    prefix: &str,
    state_dir: &str,
    restore_firewall: impl FnOnce(&str, &str),
    connect: F,
) -> anyhow::Result<async_nats::Client>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<async_nats::Client>>,
{
    restore_firewall(prefix, state_dir);
    connect().await
}

async fn serve() -> anyhow::Result<()> {
    let config = Config::from_env()?;
    config.validate()?;
    let client = boot_connect(
        &config.roles.prefix,
        &config.roles.state,
        executor::firewall::restore,
        || connect_nats(&config),
    )
    .await?;
    let started_at: DateTime<Utc> = Utc::now();
    let seal = std::sync::Arc::new(credentials::seal_key(&credentials::seal_key_path(
        &config.roles.state,
    ))?);
    tracing::info!(
        node = %config.node,
        nats = %config.nats_url,
        subjects = %config.subject_prefix,
        unit = %config.agent_unit,
        names = %config.roles.prefix,
        "orbit-agent started"
    );

    let observer = tokio::spawn(observer::run(
        client.clone(),
        subject::heartbeat(&config.subject_prefix, &config.node),
        observer::Facts::read(&config.node, started_at, &config.roles, seal.public()),
    ));
    let logs = {
        let (prefix, node) = (config.subject_prefix.clone(), config.node.clone());
        executor::logs::Hub::start(client.clone(), move |stream| {
            subject::log_stream(&prefix, &node, stream)
        })
    };
    // Reverb's boots and reports reach the node through its Caddy; the listener waits for the websocket role.
    {
        let (settings, client, subject, runtime) = (
            config.roles.clone(),
            client.clone(),
            subject::websocket_runtime(&config.subject_prefix, &config.node),
            tokio::runtime::Handle::current(),
        );
        std::thread::Builder::new()
            .name("websocket-runtime".into())
            .spawn(move || observer::websocket_runtime::serve(settings, client, subject, runtime))
            .context("start the websocket runtime listener")?;
    }
    // The vpn node's private DNS; it serves the saved zone again after a restart.
    let dns = executor::vpn::dns::Dns::start(
        tokio::runtime::Handle::current(),
        &config.roles.state,
        executor::vpn::dns::PORT,
    );
    // Ended Schedule runs in the Instance containers, for the Gateway's run records.
    tokio::spawn(observer::schedule_runs::run(
        client.clone(),
        config.subject_prefix.clone(),
        config.node.clone(),
        config.roles.clone(),
    ));
    let session_key = observer::state::SessionKey::new().context("read /dev/urandom")?;
    let changed = std::sync::Arc::new(tokio::sync::Notify::new());
    let state = tokio::spawn(observer::state::run(
        client.clone(),
        subject::state(&config.subject_prefix, &config.node),
        config.roles.clone(),
        config.node.clone(),
        session_key.clone(),
        changed.clone(),
    ));
    let ctx = executor::Context {
        started_at,
        node: config.node.clone(),
        session_key,
        agent_unit: config.agent_unit,
        roles: config.roles,
        nats: Some(executor::Nats {
            client: client.clone(),
            runtime: tokio::runtime::Handle::current(),
        }),
        subject_prefix: config.subject_prefix.clone(),
        logs,
        dns,
    };
    // The results journal: `ORBIT_AGENT_JOURNAL`, or `journal` in the agent's state folder.
    let journal_dir = std::env::var("ORBIT_AGENT_JOURNAL")
        .unwrap_or_else(|_| format!("{}/journal", ctx.roles.state));
    let journal = executor::journal::Journal::open(std::path::Path::new(&journal_dir))
        .with_context(|| format!("open the results journal {journal_dir}"))?;
    match journal.prune() {
        Ok(0) => {}
        Ok(n) => tracing::info!(results = n, "pruned old journal results"),
        Err(err) => tracing::warn!(%err, "journal prune failed"),
    }
    let executor = tokio::spawn(executor::bus::run(
        executor::bus::Bus {
            client: client.clone(),
            prefix: config.subject_prefix.clone(),
            node: config.node.clone(),
            journal,
            changed,
            running: executor::bus::Running::default(),
            seal,
        },
        ctx,
    ));

    tokio::select! {
        res = observer => res??,
        res = state => res??,
        res = executor => res??,
        _ = tokio::signal::ctrl_c() => tracing::info!("shutting down"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;

    use orbit_firewall::Failure;
    use orbit_firewall::nft::Ruleset;
    use orbit_firewall::rules::Verdict;
    use orbit_firewall::store::{Firewall, Live, LiveRule, Netfilter};
    use orbit_firewall::ufw::{Backend, IpFamily, Ufw};
    use serde_json::json;

    use super::*;

    #[derive(Default)]
    struct FakeKernel {
        tables: RefCell<Vec<Ruleset>>,
    }

    impl Netfilter for &FakeKernel {
        fn replace(&self, ruleset: &Ruleset) -> Result<(), Failure> {
            let mut tables = self.tables.borrow_mut();
            tables.retain(|t| t.table != ruleset.table);
            tables.push(ruleset.clone());
            Ok(())
        }

        fn remove(&self, table: &str) -> Result<(), Failure> {
            self.tables.borrow_mut().retain(|t| t.table != table);
            Ok(())
        }

        fn read(&self, table: &str) -> Result<Live, Failure> {
            Ok(self
                .tables
                .borrow()
                .iter()
                .find(|t| t.table == table)
                .map(|t| Live {
                    present: true,
                    comment: Some(t.comment.clone()),
                    rules: t
                        .rules
                        .iter()
                        .map(|r| LiveRule {
                            chain: r.chain.clone(),
                            comment: r.comment.clone(),
                            exprs: r.exprs.clone(),
                        })
                        .collect(),
                })
                .unwrap_or_default())
        }
    }

    struct InactiveUfw;

    impl Ufw for &InactiveUfw {
        fn status(&self) -> Result<Backend, Failure> {
            Ok(Backend::Inactive)
        }

        fn records(&self, _family: IpFamily) -> Result<String, Failure> {
            Ok(String::new())
        }

        fn ipv6(&self) -> Result<bool, Failure> {
            Ok(false)
        }

        fn apply(&self, _args: &[String]) -> Result<(), Failure> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn firewall_restore_runs_before_nats_and_enforces_deny_when_nats_connect_fails() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let nkey_path = dir.path().join("nats.nkey");
        let seed = nkeys::KeyPair::new_user().seed().unwrap();
        fs::write(&nkey_path, format!("{seed}\n")).unwrap();
        fs::set_permissions(&nkey_path, fs::Permissions::from_mode(0o600)).unwrap();

        // Save a deny rule to rules.json, then clear the kernel table to simulate a reboot.
        let kernel = FakeKernel::default();
        let ufw = InactiveUfw;
        let saved = Firewall {
            netfilter: &kernel,
            ufw: &ufw,
            table: executor::firewall::table("orbit"),
            comment_prefix: executor::firewall::ufw_comment_prefix("orbit"),
            dir: state.join("firewall"),
        };
        saved
            .ensure(
                Verdict::Deny,
                &json!({"id": 1, "port": "5432", "protocol": "tcp", "source": "any"}),
            )
            .unwrap();
        kernel.tables.borrow_mut().clear();
        assert!(kernel.tables.borrow().is_empty());

        // Bind and immediately release an ephemeral localhost port so NATS connect is guaranteed to fail.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_port = listener.local_addr().unwrap().port();
        drop(listener);

        let config = Config {
            nats_url: format!("nats://127.0.0.1:{closed_port}"),
            nats_credentials: nkey_path,
            node: "n1".into(),
            subject_prefix: DEFAULT_SUBJECT_PREFIX.into(),
            agent_unit: DEFAULT_AGENT_UNIT.into(),
            roles: executor::roles::Settings {
                http_port: 80,
                https_port: 443,
                websocket_port: 8790,
                postgres_port: 5432,
                mailpit_smtp_port: 1025,
                mailpit_ui_port: 8025,
                state: state.to_string_lossy().into_owned(),
                instance_proxy: None,
                agent: executor::roles::AgentBinary::current().unwrap(),
                prefix: "orbit".into(),
            },
        };

        let result = boot_connect(
            &config.roles.prefix,
            &config.roles.state,
            |prefix, state_dir| {
                let fw = Firewall {
                    netfilter: &kernel,
                    ufw: &ufw,
                    table: executor::firewall::table(prefix),
                    comment_prefix: executor::firewall::ufw_comment_prefix(prefix),
                    dir: std::path::Path::new(state_dir).join("firewall"),
                };
                assert_eq!(fw.restore().unwrap(), Some(true));
            },
            || {
                // Verify restore already ran BEFORE NATS connect starts.
                assert_eq!(
                    kernel.tables.borrow().len(),
                    1,
                    "firewall must be restored before connecting to NATS"
                );
                connect_nats(&config)
            },
        )
        .await;

        assert!(result.is_err(), "NATS connect should fail on closed port");
        let tables = kernel.tables.borrow();
        assert_eq!(tables.len(), 1);
        assert_eq!(tables[0].table, "orbit_firewall");
        assert!(
            tables[0]
                .rules
                .iter()
                .any(|r| r.chain == "input" && r.comment == "orbit:rule-1"),
            "deny rule must be in force despite NATS connect failure"
        );
    }
}
