//! `node.converge`: converges the roles the Hub names (`node.role_converge` each), in order.
//!
//! The Hub sends only roles whose reported state is not in sync. The agent reads the node
//! once more and skips a role that is in sync by now, unless `full`. A role that runs repeats its
//! install steps, and each step does its own work only when its result is not in place. All roles
//! run in one [`roles::Run`], so a path one role changes, such as a new runtime's `current` link,
//! restarts the services of a later role that run from it. The first
//! failing role stops the run; later roles do not run. The answer carries each role's outcome
//! and the node's fresh state, so the Hub records it without waiting for the observer.
//! A role outcome lists in `problems` what its steps met without failing, such as a development container app-dev
//! could not pin; each also drifts the role, so the next converge tries again.
//!
//! The Hub's role has two names, `hub` and the older [`orbit_proto::LEGACY_HUB_ROLE`]. An order under one name moves the
//! node's record from the other ([`role::adopt_name`]) and finds the role in sync: a rename never runs a step or
//! uninstalls anything.
//!
//! `database_servers` is every database server the Hub records on the node, with its status. The agent first makes
//! its list of active servers match it ([`database_server::sync_active`]); only those servers' containers are watched
//! and started again.

use std::collections::BTreeSet;
use std::time::Instant;

use orbit_agent_database::server as database_server;
use orbit_proto::{ActionError, is_role};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::firewall::Sent;
use super::{
    Context,
    node_setup::{Files, SetupError, SystemHost, fleet_root_ca::FleetRootCa},
    role, roles,
};
use crate::observer::state::{RUNTIME_PARTS_DRIFT, observe};

#[derive(Deserialize)]
struct DatabaseServer {
    slug: String,
    /// The Hub's status of the server: `active`, `pending`, `failed` and so on.
    status: String,
}

/// A development Instance on the node and the address the Hub records as its upstream.
#[derive(Deserialize)]
struct DevInstance {
    id: u64,
    address: String,
}

#[derive(Deserialize)]
struct Params {
    roles: Vec<String>,
    #[serde(default)]
    provider_cli: bool,
    #[serde(default)]
    host_conn_server: bool,
    #[serde(default)]
    full: bool,
    #[serde(default)]
    settings: Option<orbit_proto::RoleSettings>,
    #[serde(default)]
    database_servers: Option<Vec<DatabaseServer>>,
    /// The node's development Instances with a recorded address. With them, the app-dev instance-host step pins each
    /// running container's unpinned NIC to its address, or reports the Instance when the container holds another.
    #[serde(default)]
    instances: Option<Vec<DevInstance>>,
    /// The Fleet Root CA and this node's intermediate, for a node that serves sites.
    #[serde(default)]
    pki: Option<orbit_proto::pki::NodePki>,
    /// The PHP and Bun minors the node's app roles serve: the default PHP minor and each minor an Instance selects.
    #[serde(default)]
    runtimes: Option<orbit_proto::runtimes::NodeRuntimes>,
    /// The dynamic Conn Server pin for either or both Linux installations.
    #[serde(default)]
    conn_server: Option<orbit_proto::conn_server::ConnServerPin>,
    /// The provider CLI releases the Hub approved. The node keeps them and installs no other CLI; an order without them
    /// keeps the set the node holds.
    #[serde(default)]
    provider_clis: Option<orbit_proto::provider_cli::ApprovedSet>,
    /// The public Fleet Root CA to install in the host trust store.
    #[serde(default)]
    fleet_root_ca: Option<String>,
    /// The verified `orbit-dns` build for the `dns` role owner ([`roles::dns::activate`]).
    #[serde(default)]
    dns: Option<orbit_proto::server_binary::BinaryPin>,
    /// The broker config the Hub sends with a converge that includes the `nats` role ([`role::parse_broker`]).
    #[serde(default)]
    nats: Option<Value>,
    /// The build and config of the message bus, with a converge that includes the `bus` role ([`role::parse_bus`]).
    #[serde(default)]
    bus: Option<Value>,
    /// The active `mail-dev` holder's SMTP listener. An `app-dev` node switches to it
    /// ([`super::instance::mail_target::switch`]); without one, its development mail stays as it is.
    #[serde(default)]
    mail_target: Option<orbit_proto::MailTarget>,
}

/// Params `{"roles": [...], "full": bool, "settings"?: {...}, "database_servers"?: [{slug, driver, port, status}],
/// "instances"?: [{id, address}], "pki"?: {root, intermediate, key}, "runtimes"?: {php, bun}, "fleet_root_ca"?: PEM,
/// "dns"?: {commit, sha256, url}, "nats"?: broker config, "bus"?: {release?, server},
/// "mail_target"?: {address, port}, "hub_public_key"?: base64url, "hub_url"?: origin,
/// "retry_firewall"?: bool}`.
pub fn converge(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    super::bulk::pin_hub_key(ctx, params)?;
    super::bulk::keep_hub_url(ctx, params)?;
    converge_with_post_app_dev(
        ctx,
        params,
        crate::host_maintenance::converge_unattended_upgrades,
        |ca, prefix| ca.install(&Files::system(), &mut SystemHost, prefix),
        if params[orbit_proto::firewall::confirm::RETRY_PARAM] == true {
            super::firewall::reconcile
        } else {
            super::firewall::reconcile_unasked
        },
        super::instance::reconcile_conn_after_runtime,
    )
}

#[cfg(test)]
pub(super) fn converge_with(
    ctx: &Context,
    params: &Value,
    configure_apt: impl FnOnce() -> Result<(), String>,
    install_fleet_root_ca: impl FnOnce(&FleetRootCa, &str) -> Result<(), SetupError>,
    configure_firewall: impl FnOnce(&roles::Settings, &Sent) -> Result<(), ActionError>,
) -> Result<Value, ActionError> {
    converge_with_post_app_dev(
        ctx,
        params,
        configure_apt,
        install_fleet_root_ca,
        configure_firewall,
        |_, _, _, _| Ok(Default::default()),
    )
}

use super::instance::RuntimeChange;

type PostRuntime = Result<(bool, Vec<String>), String>;

fn converge_with_post_app_dev(
    ctx: &Context,
    params: &Value,
    configure_apt: impl FnOnce() -> Result<(), String>,
    install_fleet_root_ca: impl FnOnce(&FleetRootCa, &str) -> Result<(), SetupError>,
    configure_firewall: impl FnOnce(&roles::Settings, &Sent) -> Result<(), ActionError>,
    reconcile_after_app_dev: impl FnOnce(&Context, &roles::Settings, RuntimeChange, bool) -> PostRuntime,
) -> Result<Value, ActionError> {
    converge_with_hooks(
        &super::providers::Host::live(&ctx.roles),
        ctx,
        params,
        configure_apt,
        install_fleet_root_ca,
        configure_firewall,
        role::apply,
        observe,
        reconcile_after_app_dev,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn converge_with_hooks(
    host: &super::providers::Host<'_>,
    ctx: &Context,
    params: &Value,
    configure_apt: impl FnOnce() -> Result<(), String>,
    install_fleet_root_ca: impl FnOnce(&FleetRootCa, &str) -> Result<(), SetupError>,
    configure_firewall: impl FnOnce(&roles::Settings, &Sent) -> Result<(), ActionError>,
    mut apply_role: impl FnMut(
        &roles::Settings,
        &str,
        &[roles::Step],
        &mut roles::Run,
    ) -> Result<Vec<Value>, ActionError>,
    observe_state: impl Fn(
        &roles::Settings,
        &str,
        &crate::observer::state::SessionKey,
    ) -> orbit_proto::state::NodeState,
    reconcile_after_app_dev: impl FnOnce(&Context, &roles::Settings, RuntimeChange, bool) -> PostRuntime,
) -> Result<Value, ActionError> {
    let p = Params::deserialize(params).map_err(|e| format!("invalid params: {e}"))?;
    let firewall = Sent::of(params)?;
    if let Some(bad) = p.roles.iter().find(|r| !is_role(r)) {
        return Err(format!("unknown role: {bad}").into());
    }
    // One role under two names: an order names it once, or the node would record it twice.
    if [orbit_proto::HUB_ROLE, orbit_proto::LEGACY_HUB_ROLE]
        .iter()
        .all(|name| p.roles.iter().any(|r| r == name))
    {
        return Err(format!(
            "invalid roles: {} and {} name one role; order one of them",
            orbit_proto::HUB_ROLE,
            orbit_proto::LEGACY_HUB_ROLE
        )
        .into());
    }
    if let Some(rs) = &p.settings {
        rs.validate()
            .map_err(|e| format!("invalid settings: {e}"))?;
    }
    if let Some(pin) = &p.conn_server {
        pin.validate()
            .map_err(|e| format!("invalid conn_server: {e}"))?;
    }
    if let Some(set) = &p.provider_clis {
        set.validate()
            .map_err(|e| format!("invalid provider_clis: {e}"))?;
    }
    let broker = match &p.nats {
        Some(nats) => role::parse_broker(&json!({ "nats": nats }))?,
        None => None,
    };
    let bus = match &p.bus {
        Some(bus) => role::parse_bus(&json!({ "bus": bus }))?,
        None => None,
    };
    let fleet_root_ca = p
        .fleet_root_ca
        .as_deref()
        .map(FleetRootCa::parse)
        .transpose()
        .map_err(|e| e.to_string())?;
    let lock = role::lock(&ctx.roles)?;
    let order = super::firewall::RoleOrder::begin(&ctx.roles)?;
    configure_apt()?;
    if let Some(ca) = &fleet_root_ca {
        install_fleet_root_ca(ca, &ctx.roles.prefix).map_err(|e| e.to_string())?;
    }
    let approving = p.provider_clis.as_ref().map(|set| host.approving(set));
    let host = approving.as_ref().unwrap_or(host);
    let s = role::resolve_settings(&ctx.roles, p.settings)?
        .with_runtimes(p.runtimes)?
        .with_pki(p.pki)?
        .with_broker(broker)?
        .with_provider_clis(p.provider_clis)?
        .effective();
    // Stage any incoming ConnServerPin in memory only; `<state>/conn-server.json` is written only after
    // `app-dev` successfully installs, verifies, and flips `conn-server/current`.
    // When `p.conn_server` is `None`, `s` keeps the persisted `<state>/conn-server.json` loaded by
    // `effective()` even when `p.runtimes` is `Some(...)`.
    let plan_settings = match p
        .conn_server
        .as_ref()
        .filter(|_| p.roles.iter().any(|r| r == "app-dev"))
    {
        Some(pin) => s.with_conn_server_pin(pin),
        None => s.clone(),
    };
    if let Some(servers) = &p.database_servers {
        let recorded: Vec<(&str, database_server::Recorded)> = servers
            .iter()
            .map(|srv| {
                (
                    srv.slug.as_str(),
                    database_server::Recorded::of(&srv.status),
                )
            })
            .collect();
        database_server::sync_active(&database_server::active_servers_file(&s.state), &recorded)?;
    }
    // Before the node is read, so a role recorded under its other name is in sync under the one the Hub uses.
    for name in &p.roles {
        role::adopt_name(&plan_settings, name)?;
    }
    let mut before = observe_state(&plan_settings, &ctx.node, &ctx.session_key);
    let mut outcomes = Map::new();
    let mut app_dev_ready = false;
    let mut app_attempted = false;
    let mut app_dev_problems = BTreeSet::new();
    let mut runtime_cli_changed = false;
    let mut conn_server_changed = false;
    // One run for every role: a path one role changes restarts the services of the roles after it.
    let mut run = roles::Run::default();
    if let Some(instances) = p.instances {
        run = run.with_dev_addresses(
            instances
                .into_iter()
                .map(|i| (crate::executor::instance::container_name(i.id), i.address))
                .collect(),
        );
    }
    for name in &p.roles {
        // This order already reclaims downloads under the lock after all consumers
        // succeed. Only installation drift needs to run the role's steps again.
        if let Some(role) = before.roles.get_mut(name) {
            role.drift.retain(|d| d != RUNTIME_PARTS_DRIFT);
        }
        // The bus role itself knows whether the ordered build and config are the ones it runs.
        let ordered = name == orbit_proto::BUS_ROLE && bus.is_some();
        if !p.full && !ordered && before.roles.get(name).is_some_and(|r| r.in_sync()) {
            if name == "app-dev" {
                if let Some(pin) = &p.conn_server
                    && s.read_persisted_conn_server().as_ref() != Some(&pin.identity)
                {
                    s.save_conn_server(&pin.identity)?;
                }
                app_dev_ready = true;
            }
            outcomes.insert(name.clone(), json!({"status": "unchanged"}));
            continue;
        }
        let started = Instant::now();
        let steps = roles::install(name, &plan_settings);
        app_attempted |= matches!(name.as_str(), "app-dev" | "app-prod");
        // `dns` is the orbit-dns install, which starts the service only once a zone is saved and verifies it; the step
        // runner never starts it.
        let applied = if name == "dns" {
            roles::dns::apply(&plan_settings, p.dns.as_ref(), &steps).map(|(report, problems)| {
                for problem in problems {
                    run.problem(problem);
                }
                report
            })
        } else if name == orbit_proto::BUS_ROLE {
            roles::bus::apply(&plan_settings, bus.as_ref(), &steps)
        } else {
            apply_role(&plan_settings, name, &steps, &mut run)
        };
        let outcome = match applied {
            Ok(steps) => {
                let changed: Vec<&Value> = steps
                    .iter()
                    .filter(|st| st["changed"] == true)
                    .map(|st| &st["step"])
                    .collect();
                let changed_names: Vec<&str> = changed.iter().filter_map(|v| v.as_str()).collect();
                runtime_cli_changed |=
                    roles::runtime::agent_cli_step_changed(&plan_settings, &changed_names);
                if name == "app-dev" {
                    if let Some(pin) = &p.conn_server
                        && let Err(error) = s.save_conn_server(&pin.identity)
                    {
                        let _ = run.take_problems();
                        outcomes.insert(
                            name.clone(),
                            failed_role(&ActionError::from(error), started),
                        );
                        break;
                    }
                    app_dev_ready = true;
                    conn_server_changed |=
                        roles::runtime::conn_server_step_changed(&plan_settings, &changed_names);
                }
                let mut outcome = json!({
                    "status": "converged",
                    "steps": steps.len(),
                    "changed": changed,
                    "duration_ms": started.elapsed().as_millis() as u64,
                });
                let problems = run.take_problems();
                if name == "app-dev" {
                    app_dev_problems.extend(problems);
                } else if !problems.is_empty() {
                    outcome["problems"] = json!(problems);
                }
                outcome
            }
            Err(error) => {
                run.take_problems();
                failed_role(&error, started)
            }
        };
        let failed = outcome["status"] == "failed";
        outcomes.insert(name.clone(), outcome);
        if failed {
            break;
        }
    }
    // Reload `<state>/conn-server.json` fresh from disk: if `app-dev` upgraded Conn Server A -> B and
    // saved B, `after.conn_server` sees B; if `app-dev` failed, `after.conn_server` keeps A (never the
    // failed pin).
    let after = s.reload_conn_server();
    runtime_cli_changed |= run.provider_changed;
    let prepared = host.prepare(&mut run, p.provider_cli, runtime_cli_changed, app_attempted);
    // A provider preparation failure leaves its own pending problem. Never
    // restart through a partially written or unreloaded environment.
    let conn_server_problem = if p.host_conn_server && prepared.is_ok() {
        host.reconcile_conn_server(
            p.conn_server
                .as_ref()
                .ok_or("missing host Conn Server pin")?,
        )
        .err()
    } else {
        None
    };
    // A busy or failed adoption must not get a second restart attempt through
    // provider refresh. A successful cutover already loaded the repaired files.
    let problem = match prepared {
        Err(code) => Some(code),
        Ok(Some(refresh)) if conn_server_problem.is_none() => host.finish(refresh).err(),
        Ok(_) => None,
    };
    runtime_cli_changed |= run.provider_changed;
    let mut prune = false;
    if app_dev_ready
        || (runtime_cli_changed
            && (before.roles.contains_key("app-dev") || p.roles.iter().any(|r| r == "app-dev")))
    {
        let change = if app_dev_ready {
            RuntimeChange::AppDev {
                cli_changed: runtime_cli_changed,
            }
        } else {
            RuntimeChange::ProvidersOnly
        };
        let (needed, busy) = reconcile_after_app_dev(ctx, &after, change, conn_server_changed)?;
        prune = needed;
        app_dev_problems.extend(busy);
        if !app_dev_problems.is_empty() {
            outcomes
                .entry("app-dev")
                .or_insert_with(|| json!({"status":"unchanged"}))["problems"] =
                json!(app_dev_problems);
        }
    }
    // After the roles, so the container host is there, and before the firewall closes the old Mailpit's port. A switch
    // that fails leaves the old target serving; the node does not report the new one, so the next converge continues.
    let mail = p.mail_target.filter(|_| app_dev_ready).map(|target| {
        super::instance::mail_target::switch(ctx, &after, target, p.full).unwrap_or_else(|error| {
            json!({
                "status": "failed",
                "target": target,
                "error": orbit_redact::redact_credentials(&error),
            })
        })
    });
    // Report a failed install of the held set until it is installed, whatever the host refresh met; never as done.
    if s.provider_clis.is_some() {
        let state = std::path::Path::new(&s.state);
        if run.provider_failure.is_some() {
            orbit_agent::provider_cli::record_outcome(
                state,
                Some(orbit_proto::provider_cli::INSTALL_FAILED),
            )?;
        } else if host.installed() {
            orbit_agent::provider_cli::record_outcome(state, None)?;
        }
    }
    configure_firewall(&after, &firewall)?;
    order.done();
    if conn_server_problem.is_none()
        && problem.is_none()
        && run.provider_failure.is_none()
        && !outcomes
            .values()
            .any(|outcome| outcome["status"] == "failed")
    {
        host.reclaim_parts(&plan_settings, &after);
    }
    let state = crate::observer::state::with_instance_conn_servers(
        observe_state(&after, &ctx.node, &ctx.session_key),
        &ctx.deferred_conn_servers,
    );
    drop(lock);
    if prune {
        roles::runtime::prune_after_reconcile(&after);
    }
    let mut result = json!({"roles":outcomes,"state":state});
    if let Some(mail) = mail {
        result["mail"] = mail;
    }
    if let Some(code) = conn_server_problem {
        let field = if super::providers::defers(code) {
            "host_conn_server_problem"
        } else {
            "host_conn_server_error"
        };
        result[field] = json!(code);
    }
    if let Some(error) = problem {
        result["provider_cli_problem"] = json!(error);
    } else if run.provider_failure.is_some() {
        result["provider_cli_problem"] = json!(orbit_proto::provider_cli::INSTALL_FAILED);
    }
    Ok(result)
}

fn failed_role(error: &ActionError, started: Instant) -> Value {
    json!({
        "status": "failed",
        "error": orbit_redact::redact_credentials(error.message()),
        "error_code": error.code(),
        "duration_ms": started.elapsed().as_millis() as u64,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::tests::ctx;

    #[test]
    fn prerequisite_conflict_stops_a_role_before_it_writes_and_reports_the_code() {
        let mut ctx = ctx();
        let dir = tempfile::tempdir().unwrap();
        ctx.roles.state = dir.path().to_str().unwrap().into();
        let first = dir.path().join("would-have-been-written");
        let occupied = dir.path().join("occupied");
        std::fs::create_dir(&occupied).unwrap();
        let steps = [&first, &occupied].map(|path| roles::Step::File {
            owned: roles::Owned::root(path.to_str().unwrap(), 0o644),
            content: "config".into(),
            check: None,
        });
        let error = role::apply(&ctx.roles, "hub", &steps, &mut roles::Run::default()).unwrap_err();
        let out = failed_role(&error, Instant::now());
        assert_eq!(out["status"], "failed");
        assert_eq!(out["error_code"], "role.prerequisite_conflict");
        assert!(occupied.is_dir());
        assert!(!first.exists());
        assert!(role::applied(&ctx.roles, "hub").is_none());
    }

    #[test]
    fn transport_changes_replace_the_floor_on_an_empty_role_converge() {
        use std::{fs, path::Path};

        use orbit_proto::firewall::PolicyMode;

        use crate::executor::firewall::tests::TestKernel;

        let mut ctx = ctx();
        let dir = tempfile::tempdir().unwrap();
        ctx.roles.state = dir.path().to_str().unwrap().into();
        let marks = ctx.roles.role_marks();
        fs::create_dir_all(&marks).unwrap();
        fs::write(Path::new(&marks).join("hub"), "installed").unwrap();

        TestKernel::install_vpn(&ctx.roles);
        let kernel = TestKernel::default();
        kernel
            .restore(&ctx.roles, || Ok(PolicyMode::Enforce))
            .unwrap();
        let rules = dir.path().join("firewall/rules.json");
        fs::create_dir_all(rules.parent().unwrap()).unwrap();
        let old_rules =
            br#"{"rules":[],"ports":{"nats":4222,"agent_nats":4222,"wireguard":51820}}"#;
        fs::write(&rules, old_rules).unwrap();

        let run = |revision, [nats, agent_nats, realtime, wireguard]: [u16; 4]| {
            let port = std::num::NonZeroU16::new;
            let ports = orbit_proto::firewall::TransportPorts {
                nats: port(nats).unwrap(),
                realtime: port(realtime),
                wireguard: port(wireguard),
                ..orbit_proto::firewall::TransportPorts::bootstrap(port(agent_nats).unwrap())
            };
            let snapshot =
                orbit_proto::firewall::Snapshot::new(revision, Vec::new(), ports, Vec::new());
            converge_with(
                &ctx,
                &json!({
                    "roles": [],
                    "transport_ports": ports,
                    orbit_proto::firewall::SNAPSHOT_PARAM: snapshot,
                }),
                || Ok(()),
                |_, _| unreachable!(),
                |roles, sent| Ok(kernel.send(roles, sent)?),
            )
            .unwrap()
        };
        run(1, [4252, 4253, 4254, 51821]);
        let before = kernel.ruleset();
        run(2, [4352, 4353, 4354, 51822]);
        let after = kernel.ruleset();
        for label in [
            "floor:role-nats",
            "floor:role-nats-agent",
            "floor:role-nats-realtime",
            "floor:wireguard",
        ] {
            let exprs = |ruleset: &orbit_firewall::nft::Ruleset| {
                ruleset
                    .rules
                    .iter()
                    .find(|r| r.chain == "input" && r.comment == label)
                    .unwrap()
                    .exprs
                    .clone()
            };
            assert_ne!(exprs(&before), exprs(&after), "{label} did not change");
        }
        let stored: orbit_proto::firewall::TransportPorts =
            serde_json::from_slice::<Value>(&fs::read(&rules).unwrap())
                .and_then(|v| serde_json::from_value(v["transport_ports"].clone()))
                .unwrap();
        assert_eq!(stored.nats.get(), 4352);
        assert_eq!(stored.agent_nats.get(), 4353);
        assert_eq!(stored.realtime.unwrap().get(), 4354);
        assert_eq!(stored.wireguard.unwrap().get(), 51822);

        kernel.reboot();
        kernel
            .restore(&ctx.roles, || {
                panic!("boot must use the persisted mode and ports")
            })
            .unwrap();
        assert_eq!(kernel.ruleset(), after);
    }

    #[test]
    fn a_converge_answers_with_the_firewalls_own_code() {
        for code in ["firewall.unconfirmed", "firewall.busy"] {
            let failed = converge_with(
                &ctx(),
                &json!({"roles": []}),
                || Ok(()),
                |_, _| unreachable!(),
                |_, _| Err(ActionError::coded(code, "synthetic")),
            );
            let receipt = crate::orders::finalize(uuid::Uuid::nil(), "node.converge", failed);
            assert_eq!(receipt.error_code.as_deref(), Some(code));
        }
    }

    #[test]
    fn params_carry_the_recorded_development_addresses() {
        let p = Params::deserialize(&json!({
            "roles": ["app-dev"],
            "instances": [{"id": 3, "address": "10.253.0.30"}],
        }))
        .unwrap();
        let instances = p.instances.unwrap();
        assert_eq!(
            (instances[0].id, instances[0].address.as_str()),
            (3, "10.253.0.30")
        );
        assert!(
            Params::deserialize(&json!({"roles": [], "instances": [{"id": 3}]})).is_err(),
            "an Instance without its address"
        );
    }

    fn converge_for_test(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
        converge_with(
            ctx,
            params,
            || Ok(()),
            |_, _| unreachable!(),
            crate::executor::firewall::reconcile,
        )
    }

    /// The Hub renames its role, or an older Hub names it as before: the node's record moves to the order's name with
    /// its digest, and no step runs.
    #[test]
    fn renaming_the_hub_role_moves_its_record_without_running_a_step() {
        use orbit_proto::{HUB_ROLE, LEGACY_HUB_ROLE};

        let ctx = ctx();
        let marks = || {
            let mut marks: Vec<_> = std::fs::read_dir(ctx.roles.role_marks())
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .map(|path| {
                    let digest = std::fs::read_to_string(&path).unwrap();
                    (path.file_name().unwrap().to_owned(), digest)
                })
                .collect();
            marks.sort();
            marks
        };
        converge_for_test(&ctx, &json!({"roles": [LEGACY_HUB_ROLE]})).unwrap();
        let [(_, digest)] = marks().try_into().unwrap();
        for (order, former) in [
            (HUB_ROLE, LEGACY_HUB_ROLE),
            (LEGACY_HUB_ROLE, HUB_ROLE),
            (HUB_ROLE, LEGACY_HUB_ROLE),
        ] {
            let out = converge_with_hooks(
                &crate::executor::providers::Host::live(&ctx.roles),
                &ctx,
                &json!({"roles": [order]}),
                || Ok(()),
                |_, _| unreachable!(),
                crate::executor::firewall::reconcile,
                |_, role, _, _| panic!("a rename to {role} runs no step"),
                observe,
                |_, _, _, _| unreachable!(),
            )
            .unwrap();
            assert_eq!(out["roles"][order]["status"], "unchanged", "{out}");
            assert!(out["state"]["roles"][former].is_null(), "{out}");
            assert!(out["state"]["roles"][order]["applied"].is_string());
            assert_eq!(marks(), [(order.into(), digest.clone())]);
        }

        // A Hub that restarted during a rename keeps the former name: a full converge under it leaves that mark alone.
        let full = json!({"roles": [LEGACY_HUB_ROLE], "full": true});
        let out = converge_for_test(&ctx, &full).unwrap();
        assert_eq!(out["roles"][LEGACY_HUB_ROLE]["status"], "converged");
        assert_eq!(marks(), [(LEGACY_HUB_ROLE.into(), digest.clone())]);
        // An order with both names is refused before it writes a second mark.
        let both = json!({"roles": [HUB_ROLE, LEGACY_HUB_ROLE], "full": true});
        let refused = converge_for_test(&ctx, &both).unwrap_err();
        assert!(refused.message().contains("name one role"), "{refused}");
        assert_eq!(marks(), [(LEGACY_HUB_ROLE.into(), digest.clone())]);
        let _ = std::fs::remove_dir_all(&ctx.roles.state);
    }

    #[test]
    fn an_in_sync_role_is_skipped_unless_full() {
        let ctx = ctx();
        // Hub installs nothing, so converging it touches nothing on the host.
        let out = converge_for_test(&ctx, &json!({"roles": ["hub"]})).unwrap();
        assert_eq!(out["roles"]["hub"]["status"], "converged");
        assert!(out["state"]["roles"]["hub"]["applied"].is_string());

        let out = converge_for_test(&ctx, &json!({"roles": ["hub"]})).unwrap();
        assert_eq!(out["roles"]["hub"]["status"], "unchanged");

        let out = converge_for_test(&ctx, &json!({"roles": ["hub"], "full": true})).unwrap();
        assert_eq!(out["roles"]["hub"]["status"], "converged");
        std::fs::remove_dir_all(&ctx.roles.state).unwrap();
    }

    #[test]
    fn converge_with_empty_settings_clears_previous_role_settings_and_reports_empty_digest() {
        let ctx = ctx();
        let initial = orbit_proto::RoleSettings {
            caddy_http_port: Some(8480),
            ..Default::default()
        };
        let out = converge_for_test(
            &ctx,
            &json!({"roles": ["hub"], "settings": {"caddy_http_port": 8480}}),
        )
        .unwrap();
        assert_eq!(out["state"]["role_settings"], initial.digest());
        assert_eq!(ctx.roles.effective().http_port, 8480);

        let out = converge_for_test(&ctx, &json!({"roles": ["hub"], "settings": {}})).unwrap();
        assert_eq!(
            out["state"]["role_settings"],
            orbit_proto::RoleSettings::default().digest()
        );
        assert_eq!(ctx.roles.effective().http_port, 80);
        std::fs::remove_dir_all(&ctx.roles.state).unwrap();
    }

    #[test]
    fn converge_records_the_runtime_set_reports_its_digest_and_drops_unpinned_minors() {
        use orbit_proto::runtimes::NodeRuntimes;
        let ctx = ctx();
        // Before a Hub sends a set, the node serves the default PHP minor alone.
        let out = converge_for_test(&ctx, &json!({"roles": ["hub"]})).unwrap();
        assert_eq!(out["state"]["runtimes"], NodeRuntimes::default().digest());

        let bun = orbit_proto::runtimes::bun().default;
        let sent = json!({"php": ["8.5"], "bun": [bun]});
        let out = converge_for_test(&ctx, &json!({"roles": ["hub"], "runtimes": sent})).unwrap();
        let held: NodeRuntimes = serde_json::from_value(sent).unwrap();
        assert_eq!(out["state"]["runtimes"], held.digest());
        assert_eq!(ctx.roles.effective().runtimes(), held);
        // A converge without a set keeps the recorded one.
        let out = converge_for_test(&ctx, &json!({"roles": ["hub"]})).unwrap();
        assert_eq!(out["state"]["runtimes"], held.digest());

        // A minor this build does not pin is dropped and the default PHP minor kept, without refusing the converge.
        let out = converge_for_test(
            &ctx,
            &json!({"roles": ["hub"], "runtimes": {"php": ["7.0"], "bun": [bun, "9.9"]}}),
        )
        .unwrap();
        assert_ne!(out["roles"]["hub"]["status"], "failed");
        assert_eq!(ctx.roles.effective().runtimes(), held);
        assert_eq!(out["state"]["runtimes"], held.digest());
        std::fs::remove_dir_all(&ctx.roles.state).unwrap();
    }

    #[test]
    fn converge_keeps_the_pki_privately_and_reports_its_digest() {
        use std::os::unix::fs::PermissionsExt;
        let ctx = ctx();
        let pki = json!({"root": "ROOT", "intermediate": "INTER", "key": "THE KEY"});
        let out = converge_for_test(&ctx, &json!({"roles": ["hub"], "pki": pki})).unwrap();
        let held: orbit_proto::pki::NodePki = serde_json::from_value(pki).unwrap();
        assert_eq!(out["state"]["pki"], held.digest());
        let path = ctx.roles.pki_path();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        // A restarted agent reads it back.
        assert_eq!(ctx.roles.effective().pki, Some(held));
        // The answer and the node state never carry the key.
        assert!(!out.to_string().contains("THE KEY"));
        // Without a PKI the node keeps none.
        let out = converge_for_test(&ctx, &json!({"roles": ["hub"]})).unwrap();
        assert!(out["state"].get("pki").is_none(), "{out}");
        assert!(!std::path::Path::new(&path).exists());
        std::fs::remove_dir_all(&ctx.roles.state).unwrap();
    }

    #[test]
    fn refuses_unknown_roles_and_ignores_unknown_fields() {
        let ctx = ctx();
        assert_eq!(
            converge_for_test(&ctx, &json!({"roles": ["nope"]})).unwrap_err(),
            "unknown role: nope".into()
        );
        assert!(converge_for_test(&ctx, &json!({"roles": [], "base": true})).is_ok());
        assert!(converge_for_test(&ctx, &json!({})).is_err());
    }

    #[test]
    fn post_runtime_contention_drifts_the_receipt_and_retries_with_a_matching_plan_after_restart() {
        use crate::executor::{instance, instance_lock};

        let mut first = ctx();
        let dir = tempfile::tempdir().unwrap();
        first.roles.state = dir.path().to_str().unwrap().into();
        let params = json!({"roles":["app-dev"],"settings":{"nested_fleet":true}});
        let project = "orbit-nested";
        let names = [instance::container_name(901_382)];
        let problem = "orbit-nested/instance-901382: instance.busy: maintenance deferred";
        // Keep real plan marks and persisted drift. This temporary host has no installed services.
        let read = |s: &roles::Settings, node: &str, key: &crate::observer::state::SessionKey| {
            let mut state = observe(s, node, key);
            if let Some(role) = state.roles.get_mut("app-dev") {
                role.drift.retain(|d| d.contains("instance.busy"));
            }
            state
        };
        let converge = |ctx: &Context, listed: &[String]| {
            converge_with_hooks(
                &super::super::providers::Host::live(&ctx.roles),
                ctx,
                &params,
                || Ok(()),
                |_, _| unreachable!(),
                |_, _| Ok(()),
                |s, name, steps, _| {
                    role::record_applied(s, name, &roles::check::plan_digest(steps))?;
                    Ok(vec![])
                },
                read,
                |ctx, s, _, _| {
                    instance::reconcile_project_after_runtime(
                        ctx,
                        s,
                        project,
                        listed,
                        &[],
                        RuntimeChange::AppDev { cli_changed: false },
                    )
                },
            )
            .unwrap()
        };
        let order = instance_lock::hold(901_382);
        let receipt = converge(&first, &names);
        assert_eq!(receipt["roles"]["app-dev"]["status"], "converged");
        assert_eq!(receipt["roles"]["app-dev"]["problems"], json!([problem]));
        assert_eq!(
            receipt["state"]["roles"]["app-dev"]["drift"],
            json!([problem])
        );
        assert_eq!(
            first.deferred_conn_servers.snapshot(),
            [(project.to_string(), names[0].clone())]
        );
        drop(order);

        let mut restarted = ctx();
        restarted.roles.state.clone_from(&first.roles.state);
        let state = read(&restarted.roles, &restarted.node, &restarted.session_key);
        let dev = &state.roles["app-dev"];
        assert_eq!(dev.applied.as_ref(), Some(&dev.planned));
        assert_eq!(dev.drift, [problem]);
        assert!(!dev.in_sync());
        // The destroy completed. The next ordinary converge clears the stale Conn marker.
        let repaired = converge(&restarted, &[]);
        assert_eq!(repaired["roles"]["app-dev"]["status"], "converged");
        assert_eq!(repaired["state"]["roles"]["app-dev"]["drift"], json!([]));
        assert_eq!(
            converge(&restarted, &[])["roles"]["app-dev"]["status"],
            "unchanged"
        );
    }

    #[test]
    fn app_only_runtime_parts_drift_requests_one_offline_cleanup_after_a_successful_mark() {
        use std::{fs, os::unix::fs::DirBuilderExt as _};

        for (name, filename) in [
            ("app-dev", roles::pins::NODE.sha256),
            ("app-prod", ".download-0ad55e8b-c547-426d-9f2d-cb3f09d5bf76"),
        ] {
            let mut ctx = ctx();
            let dir = tempfile::tempdir().unwrap();
            ctx.roles.state = dir.path().display().to_string();
            let cache = dir.path().join("runtime-parts");
            fs::DirBuilder::new().mode(0o755).create(&cache).unwrap();
            let seed = orbit_proto::conn_server::ConnServerIdentity {
                commit: "a".repeat(40),
                sha256: orbit_proto::pki::sha256_hex(b"seed"),
                bytes: 4,
            };
            if name == "app-prod" {
                ctx.roles.save_conn_server(&seed).unwrap();
            }
            let plan = roles::install(name, &ctx.roles.effective());
            role::record_applied(&ctx.roles, name, &roles::check::plan_digest(&plan)).unwrap();
            // Ignore only the unrelated host services and files absent from this temp root.
            let baseline = observe(&ctx.roles, &ctx.node, &ctx.session_key);
            let read =
                |s: &roles::Settings, node: &str, key: &crate::observer::state::SessionKey| {
                    let mut state = observe(s, node, key);
                    let role = state.roles.get_mut(name).unwrap();
                    assert_eq!(role.applied.as_ref(), Some(&role.planned));
                    role.drift
                        .retain(|d| !baseline.roles[name].drift.contains(d));
                    assert!(
                        !state
                            .conn_server_observation
                            .as_ref()
                            .unwrap()
                            .provider_cli_pending
                    );
                    state
                };
            if name == "app-prod" {
                fs::write(cache.join(&seed.sha256), "seed").unwrap();
                assert!(read(&ctx.roles, &ctx.node, &ctx.session_key).roles[name].in_sync());
            }
            let part = cache.join(filename);
            fs::write(&part, "left behind").unwrap();
            let report = read(&ctx.roles, &ctx.node, &ctx.session_key);
            let pending: Vec<_> = report
                .roles
                .iter()
                .filter(|(_, r)| !r.in_sync())
                .map(|(n, _)| n.as_str())
                .collect();
            assert_eq!(pending, [name]);
            let receipt = converge_with_hooks(
                &super::super::providers::Host::live(&ctx.roles),
                &ctx,
                &json!({"roles":pending}),
                || Ok(()),
                |_, _| unreachable!(),
                |_, _| {
                    assert!(part.is_file());
                    Ok(())
                },
                |_, _, _, _| panic!("cleanup alone must not reinstall the role"),
                |s, node, key| {
                    let lock = fs::File::open(dir.path().join("roles.lock")).unwrap();
                    assert!(matches!(lock.try_lock(), Err(fs::TryLockError::WouldBlock)));
                    read(s, node, key)
                },
                |_, _, _, _| Ok(Default::default()),
            )
            .unwrap();
            assert!(receipt.get("provider_cli_problem").is_none());
            assert_eq!(receipt["roles"][name]["status"], "unchanged");
            assert_eq!(receipt["state"]["roles"][name]["drift"], json!([]));
            assert!(!part.exists());
            if name == "app-prod" {
                assert_eq!(fs::read(cache.join(&seed.sha256)).unwrap(), b"seed");
            }
            assert!(read(&ctx.roles, &ctx.node, &ctx.session_key).roles[name].in_sync());
        }
    }

    #[test]
    fn runtime_parts_survive_all_roles_and_failed_orders_then_clear_on_success_or_skip() {
        use std::fs;
        use std::os::unix::fs::DirBuilderExt as _;

        let mut ctx = ctx();
        let dir = tempfile::tempdir().unwrap();
        ctx.roles.state = dir.path().display().to_string();
        let cache = dir.path().join("runtime-parts");
        // Match the role's cache mode even under the task runner's 0002 umask.
        fs::DirBuilder::new().mode(0o755).create(&cache).unwrap();
        let part = cache.join(roles::pins::NODE.sha256);
        let seed = orbit_proto::conn_server::ConnServerIdentity {
            commit: "a".repeat(40),
            sha256: "b".repeat(64),
            bytes: 42,
        };
        ctx.roles.save_conn_server(&seed).unwrap();
        fs::write(cache.join(&seed.sha256), [1; 42]).unwrap();
        let run = |full: bool, fail: bool| {
            converge_with_hooks(
                &super::super::providers::Host::live(&ctx.roles),
                &ctx,
                &json!({"roles":["app-prod", "app-dev"], "full":full}),
                || Ok(()),
                |_, _| unreachable!(),
                |_, _| {
                    assert!(part.is_file(), "cleanup must wait for the full order");
                    Ok(())
                },
                |_, name, _, _| {
                    assert!(full && part.is_file());
                    if fail && name == "app-dev" {
                        return Err("interrupted install".to_string().into());
                    }
                    Ok(vec![])
                },
                |s, node, key| {
                    let mut state = observe(s, node, key);
                    for name in ["app-dev", "app-prod"] {
                        state.roles.insert(
                            name.to_owned(),
                            orbit_proto::state::RoleState {
                                planned: "same".into(),
                                applied: Some("same".into()),
                                drift: vec![],
                            },
                        );
                    }
                    state
                },
                |_, _, _, _| {
                    assert!(part.is_file());
                    Ok(Default::default())
                },
            )
            .unwrap()
        };
        fs::write(&part, "node").unwrap();
        assert_eq!(run(true, true)["roles"]["app-dev"]["status"], "failed");
        assert!(part.is_file());
        assert_eq!(run(true, false)["roles"]["app-dev"]["status"], "converged");
        assert!(!part.exists());
        fs::write(&part, "warm").unwrap();
        assert_eq!(run(false, false)["roles"]["app-dev"]["status"], "unchanged");
        assert!(!part.exists());
        assert!(cache.join(&seed.sha256).is_file());
    }

    #[test]
    fn post_runtime_hook_triggers_only_after_app_dev_and_detects_agent_cli_changes() {
        let s = crate::executor::roles::tests::settings("orbit");
        assert!(roles::runtime::agent_cli_step_changed(
            &s,
            &["link /opt/orbit-runtime/bin/agy -> ../agy/current/agy"]
        ));
        assert!(roles::runtime::agent_cli_step_changed(
            &s,
            &["link /opt/orbit-runtime/grok/current -> 2.0.21"]
        ));
        assert!(roles::runtime::agent_cli_step_changed(
            &s,
            &["runtime agy 1.5.30"]
        ));
        assert!(!roles::runtime::agent_cli_step_changed(
            &s,
            &["caddy load", "service orbit-mailpit.service"]
        ));

        // Non-app-dev converge does not invoke the post-app-dev Conn reconciliation hook.
        let ctx = ctx();
        let called = std::cell::Cell::new(false);
        converge_with_post_app_dev(
            &ctx,
            &json!({"roles": ["hub"]}),
            || Ok(()),
            |_, _| unreachable!(),
            crate::executor::firewall::reconcile,
            |_, _, _, _| {
                called.set(true);
                Ok(Default::default())
            },
        )
        .unwrap();
        assert!(!called.get());
        std::fs::remove_dir_all(&ctx.roles.state).unwrap();
    }

    #[test]
    fn converge_rejects_invalid_conn_server_pin_and_never_persists_uninstalled_conn_server() {
        let ctx = ctx();

        // Invalid commit SHA is refused before locking or mutating state.
        let bad_commit = json!({
            "roles": ["hub"],
            "conn_server": {
                "commit": "not-a-sha",
                "sha256": "b".repeat(64),
                "bytes": 1024,
                "url": "https://s3.example.test/conn-server.tar.gz?X-Amz-Signature=secret"
            }
        });
        let err = converge_for_test(&ctx, &bad_commit).unwrap_err();
        assert!(err.message().starts_with("invalid conn_server:"), "{err}");
        assert!(!err.message().contains("secret"), "{err}");

        // Plaintext HTTP URL is refused.
        let bad_url = json!({
            "roles": ["hub"],
            "conn_server": {
                "commit": "a".repeat(40),
                "sha256": "b".repeat(64),
                "bytes": 1024,
                "url": "http://s3.example.test/conn-server.tar.gz?token=secret"
            }
        });
        let err = converge_for_test(&ctx, &bad_url).unwrap_err();
        assert!(err.message().starts_with("invalid conn_server:"), "{err}");
        assert!(!err.message().contains("secret"), "{err}");

        // The pin has one name: an order that calls it anything else carries none.
        let retired = json!({"station": bad_url["conn_server"]});
        assert_eq!(role::parse_conn_server(&retired).unwrap(), None);

        // Converging a non-app-dev role with a valid ConnServerPin does not write conn-server.json
        // and NodeState.conn_server stays absent (truthful reporting: Conn Server not installed).
        let valid_pin = json!({
            "roles": ["hub"],
            "conn_server": {
                "commit": "a".repeat(40),
                "sha256": "b".repeat(64),
                "bytes": 1024,
                "url": "https://s3.example.test/conn-server.tar.gz?X-Amz-Signature=secret"
            }
        });
        let out = converge_for_test(&ctx, &valid_pin).unwrap();
        assert!(out["state"].get("conn_server").is_none(), "{out}");
        assert!(!std::path::Path::new(&ctx.roles.conn_server_path()).exists());
        assert!(!out.to_string().contains("secret"), "{out}");

        // Conn Server step change detection covers fetch, unpack, and current symlink flip of the
        // digest-keyed install and of any other folder `current` is moved to.
        let s = crate::executor::roles::tests::settings("orbit");
        let digest = "b".repeat(64);
        assert!(roles::runtime::conn_server_step_changed(
            &s,
            &[format!("fetch Conn Server {digest}").as_str()]
        ));
        assert!(roles::runtime::conn_server_step_changed(
            &s,
            &[format!("runtime conn-server {digest}").as_str()]
        ));
        assert!(roles::runtime::conn_server_step_changed(
            &s,
            &[format!("link /opt/orbit-runtime/conn-server/current -> {digest}").as_str()]
        ));
        assert!(roles::runtime::conn_server_step_changed(
            &s,
            &["link /opt/orbit-runtime/conn-server/current -> 0.7.5"]
        ));
        assert!(!roles::runtime::conn_server_step_changed(
            &s,
            &["runtime claude 2.1.346"]
        ));

        std::fs::remove_dir_all(&ctx.roles.state).unwrap();
    }

    #[test]
    fn conn_server_lifecycle_preserves_pin_across_runtimes_updates_reloads_on_upgrade_and_heals_in_sync()
     {
        use orbit_proto::conn_server::ConnServerIdentity;

        let ctx = ctx();
        let pin_a = ConnServerIdentity {
            commit: "a".repeat(40),
            sha256: "1".repeat(64),
            bytes: 10_000,
        };
        let pin_b = ConnServerIdentity {
            commit: "b".repeat(40),
            sha256: "2".repeat(64),
            bytes: 20_000,
        };
        let bun = orbit_proto::runtimes::bun().default;

        // Seed `<state>/conn-server.json` with Conn Server A.
        ctx.roles.save_conn_server(&pin_a).unwrap();

        // (i) params.runtimes = Some(...), params.conn_server = None must preserve persisted Conn Server A
        // in both plan_settings (app-dev install steps) and post-converge reconcile settings.
        let planned_conn_server = std::cell::RefCell::new(None);
        let reconciled_conn_server = std::cell::RefCell::new(None);
        converge_with_hooks(
            &super::super::providers::Host::live(&ctx.roles),
            &ctx,
            &json!({
                "roles": ["app-dev"],
                "runtimes": {"php": ["8.5"], "bun": [bun]},
            }),
            || Ok(()),
            |_, _| unreachable!(),
            |_, _| Ok(()),
            |s, role, steps, _| {
                assert_eq!(role, "app-dev");
                *planned_conn_server.borrow_mut() = s.conn_server.clone();
                // Must plan Conn Server A, never silently drop the persisted pin.
                assert!(steps.iter().any(|st| matches!(
                    st,
                    roles::Step::RuntimeConnServer { id, .. } if id == &pin_a.sha256
                )));
                role::record_applied(s, role, &roles::check::plan_digest(steps))?;
                Ok(vec![])
            },
            observe,
            |_, s, _, _| {
                *reconciled_conn_server.borrow_mut() = s.conn_server.clone();
                Ok(Default::default())
            },
        )
        .unwrap();
        assert_eq!(*planned_conn_server.borrow(), Some(pin_a.clone()));
        assert_eq!(*reconciled_conn_server.borrow(), Some(pin_a.clone()));
        assert_eq!(ctx.roles.read_persisted_conn_server(), Some(pin_a.clone()));

        // (ii) Upgrading Conn Server A -> B with params.runtimes = None and params.conn_server = Some(pin_B)
        // must reload `after.conn_server == Some(pin_B)` for observe, reconcile, and the installed layout.
        let observed_after = std::cell::RefCell::new(None);
        let reconciled_after = std::cell::RefCell::new(None);
        converge_with_hooks(
            &super::super::providers::Host::live(&ctx.roles),
            &ctx,
            &json!({
                "roles": ["app-dev"],
                "conn_server": {
                    "commit": pin_b.commit,
                    "sha256": pin_b.sha256,
                    "bytes": pin_b.bytes,
                    "url": "https://s3.example.test/conn-server-b.tar.gz?X-Amz-Signature=sig-b"
                }
            }),
            || Ok(()),
            |_, _| unreachable!(),
            |_, _| Ok(()),
            |s, role, steps, _| {
                assert_eq!(s.conn_server.as_ref(), Some(&pin_b));
                assert!(steps.iter().any(|st| matches!(
                    st,
                    roles::Step::RuntimeConnServer { id, .. } if id == &pin_b.sha256
                )));
                role::record_applied(s, role, &roles::check::plan_digest(steps))?;
                Ok(vec![json!({
                    "step": format!("link /opt/orbit-runtime/conn-server/current -> {}", pin_b.sha256),
                    "changed": true
                })])
            },
            |s, node, key| {
                *observed_after.borrow_mut() = s.conn_server.clone();
                let mut state = observe(s, node, key);
                // Simulate disk matching pin_b once installed.
                state.conn_server = s.conn_server.as_ref().map(ConnServerIdentity::digest);
                state
            },
            |_, s, _, conn_server_changed| {
                assert!(conn_server_changed);
                *reconciled_after.borrow_mut() = s.conn_server.clone();
                Ok(Default::default())
            },
        )
        .unwrap();
        assert_eq!(*observed_after.borrow(), Some(pin_b.clone()));
        assert_eq!(*reconciled_after.borrow(), Some(pin_b.clone()));
        let layout_after = roles::runtime::Layout::of_dev(
            &ctx.roles.effective().runtimes(),
            reconciled_after.borrow().as_ref(),
        );
        assert_eq!(layout_after.conn_server.as_ref(), Some(&pin_b.sha256));

        // (iii) `in_sync` fast-path heals missing or stale `<state>/conn-server.json`.
        std::fs::remove_file(ctx.roles.conn_server_path()).unwrap();
        assert_eq!(ctx.roles.read_persisted_conn_server(), None);
        let apply_called = std::cell::Cell::new(false);
        let reconciled_healed = std::cell::RefCell::new(None);
        let out = converge_with_hooks(
            &super::super::providers::Host::live(&ctx.roles),
            &ctx,
            &json!({
                "roles": ["app-dev"],
                "conn_server": {
                    "commit": pin_b.commit,
                    "sha256": pin_b.sha256,
                    "bytes": pin_b.bytes,
                    "url": "https://s3.example.test/conn-server-b.tar.gz?X-Amz-Signature=sig-b-2"
                }
            }),
            || Ok(()),
            |_, _| unreachable!(),
            |_, _| Ok(()),
            |_, _, _, _| {
                apply_called.set(true);
                Ok(vec![])
            },
            |s, node, key| {
                let mut state = observe(s, node, key);
                // Simulate app-dev already in sync on disk for pin_b.
                if let Some(applied) = role::applied(s, "app-dev") {
                    let planned = roles::check::plan_digest(&roles::install("app-dev", s));
                    state.roles.insert(
                        "app-dev".into(),
                        orbit_proto::state::RoleState {
                            planned: key.mark(&planned),
                            applied: Some(key.mark(&applied)),
                            drift: vec![],
                        },
                    );
                }
                state.conn_server = s.conn_server.as_ref().map(ConnServerIdentity::digest);
                state
            },
            |_, s, _, _| {
                *reconciled_healed.borrow_mut() = s.conn_server.clone();
                Ok(Default::default())
            },
        )
        .unwrap();
        assert!(!apply_called.get(), "in_sync fast-path must skip apply");
        assert_eq!(out["roles"]["app-dev"]["status"], "unchanged");
        assert_eq!(ctx.roles.read_persisted_conn_server(), Some(pin_b.clone()));
        assert_eq!(*reconciled_healed.borrow(), Some(pin_b.clone()));
        assert_eq!(out["state"]["conn_server"], pin_b.digest());

        std::fs::remove_dir_all(&ctx.roles.state).unwrap();
    }

    /// Without an approved Conn Server from the Hub's promoted release (no `conn_server` in the order and no
    /// `<state>/conn-server.json`), `app-dev` plans no Conn Server at all, never an embedded version, and both a new and an
    /// existing Instance on the cold node fail closed with the named missing-release error.
    #[test]
    fn conn_server_converge_fails_closed_without_promotion() {
        use roles::runtime::ConnServerUse;

        let ctx = ctx();
        assert_eq!(ctx.roles.read_persisted_conn_server(), None);
        let bun = orbit_proto::runtimes::bun().default;
        let planned = std::cell::RefCell::new(None);
        let reconciled = std::cell::RefCell::new(None);
        let out = converge_with_hooks(
            &super::super::providers::Host::live(&ctx.roles),
            &ctx,
            &json!({"roles": ["app-dev"], "runtimes": {"php": ["8.5"], "bun": [bun]}}),
            || Ok(()),
            |_, _| unreachable!(),
            |_, _| Ok(()),
            |s, role, steps, _| {
                assert_eq!(role, "app-dev");
                assert_eq!(s.conn_server, None);
                *planned.borrow_mut() = Some(steps.to_vec());
                role::record_applied(s, role, &roles::check::plan_digest(steps))?;
                Ok(vec![])
            },
            observe,
            |_, s, _, conn_server_changed| {
                assert!(!conn_server_changed, "no Conn Server was installed");
                *reconciled.borrow_mut() = Some(s.conn_server.clone());
                Ok(Default::default())
            },
        )
        .unwrap();
        let steps = planned.borrow_mut().take().expect("app-dev planned");
        assert!(
            !steps.iter().any(|st| matches!(
                st,
                roles::Step::FetchConnServer { .. } | roles::Step::RuntimeConnServer { .. }
            )),
            "no Conn Server install without an approved release: {steps:?}"
        );
        assert!(!steps.iter().any(|st| matches!(
            st,
            roles::Step::Link { path, .. } if path.ends_with("/conn-server/current")
        )));
        assert!(!steps.iter().any(|st| matches!(
            st,
            roles::Step::Fetch { url, .. } if url.contains("conn-server")
        )));
        let keep = steps
            .iter()
            .find_map(|st| match st {
                roles::Step::RuntimePrune { keep, .. } => Some(keep),
                _ => None,
            })
            .expect("prune");
        assert_eq!(keep.conn_server, None);
        assert_eq!(*reconciled.borrow(), Some(None));
        assert!(out["state"].get("conn_server").is_none(), "{out}");
        assert_eq!(ctx.roles.read_persisted_conn_server(), None);

        // The `conn` phase installs nothing either: an explicit missing-release error for both uses. A prefix of its
        // own keeps a real runtime folder on the test host out of it.
        let mut s = ctx.roles.effective();
        s.prefix = "orbit-conn-server-fails-closed".into();
        for purpose in [ConnServerUse::NewInstance, ConnServerUse::ExistingInstance] {
            let err = roles::runtime::ensure_host_conn_server(&s, purpose).unwrap_err();
            assert!(
                err.starts_with("conn.conn_server_release_missing:"),
                "{err}"
            );
        }
        assert!(
            !std::path::Path::new(&roles::runtime::root(&s))
                .join(roles::runtime::conn_server::DIR_NAME)
                .exists()
        );

        std::fs::remove_dir_all(&ctx.roles.state).unwrap();
    }
}
