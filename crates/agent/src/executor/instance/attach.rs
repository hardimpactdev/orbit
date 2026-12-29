//! `instance.connection_environment`: what an Instance's attached databases and websocket app need in its container, as
//! Orbit's `instance:database:add` and `instance:websocket:add` open the path (`incus.acl.ensure`, the hosts line) and
//! write `.env`:
//!
//! 1. The container's access ([`Access`], the whole desired set each time):
//!    - its own network ACL with one rule per attached server ([`access::instance_acl`]), on its NIC beside the guard
//!      ACL. With no server left the ACL allows nothing; the NIC keeps it and every other key, such as a release's
//!      reserved address. The ACL is shared by every container of the Instance, so only the Instance's destroy deletes
//!      it.
//!    - Orbit's managed lines in `/etc/hosts` (`<address> <name> # <prefix>`), such as `reverb.orbit`. The container
//!      trusts those servers' certificates through the Fleet Root CA its image carries.
//! 2. The keys in `.env`, changed in place by Orbit's `.env` editor ([`orbit_host::dotenv_edit`]); the lines Orbit wrote for keys
//!    that left go. The file keeps its owner and mode; a link or any other entry that is not a regular file is refused.
//! 3. When `.env` changed: Laravel's cached configuration goes and the Instance's running units restart.
//!
//! A production Instance (`"flavor": "production"`) changes its live release container, under the release lock. With no
//! release serving yet, the node changes nothing (`"status": "deferred"`): every release build applies the same access
//! and `.env` from the Hub's plan ([`converge`]), as Orbit's stored keys are the source for the next release.

use std::collections::BTreeSet;
use std::net::Ipv4Addr;

use orbit_incus::{AclRequest, DeviceRequest, Local};
use orbit_proto::production::ReleaseRole;
use serde::Deserialize;
use serde_json::{Value, json};

use sha2::{Digest as _, Sha256};

use super::incus;
use super::incus::{exec_private, push_file};
use super::release;
use super::{Context, container_name, in_workspace, parse, project_of};
use crate::executor::roles::{Settings, access};
use orbit_host::{DotenvPair as Pair, DotenvWritten as Written, dotenv_check, dotenv_edit};

#[derive(Debug, Deserialize)]
struct Params {
    /// `production` for a production Instance; absent for a development container.
    #[serde(default)]
    flavor: Option<String>,
    /// Which side of a production release this action targets (`combined`, `web`, or `worker`).
    #[serde(default)]
    role: ReleaseRole,
    instance_id: u64,
    /// The application folder, which holds `.env`.
    application: String,
    environment: Environment,
    access: Access,
    /// When true on a running development container, clears `boot.autostart=false` so a default exempted by a
    /// Node service attachment preserves normal startup semantics across host reboots.
    #[serde(default)]
    restore_autostart: bool,
}

#[derive(Debug, Deserialize)]
struct Environment {
    /// Keys to write. Their values are secrets.
    #[serde(default)]
    set: Vec<Pair>,
    /// Lines Orbit wrote that must go.
    #[serde(default)]
    remove: Vec<Written>,
}

/// Everything the Instance's attachments need it to reach, after the change.
#[derive(Debug, Default, Deserialize)]
pub(super) struct Access {
    #[serde(default)]
    endpoints: BTreeSet<access::Endpoint>,
    #[serde(default)]
    hosts: BTreeSet<Host>,
}

/// One managed `/etc/hosts` line.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
struct Host {
    address: Ipv4Addr,
    name: String,
}

const HOSTS: &str = "/etc/hosts";

fn check(wanted: &Access) -> Result<(), String> {
    if let Some(e) = wanted.endpoints.iter().find(|e| e.port == 0) {
        return Err(format!("access endpoint {} has port 0", e.address));
    }
    if let Some(h) = wanted
        .hosts
        .iter()
        .find(|h| !access::valid_hostname(&h.name))
    {
        return Err(format!("access host {:?} is not a host name", h.name));
    }
    Ok(())
}

/// What a change reaches on the node, after [`converge`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Reached {
    pub acl: bool,
    pub hosts: bool,
}

impl Reached {
    pub fn changed(self) -> bool {
        self.acl || self.hosts
    }
}

/// Checks `wanted` and converges the container's access to it: its own ACL and NIC and the managed
/// hosts lines. The release build calls it for every release container
/// it installs.
pub(super) fn converge(
    s: &Settings,
    instance_id: u64,
    project: &str,
    name: &str,
    wanted: &Access,
) -> Result<Reached, String> {
    check(wanted)?;
    let acl = converge_acl(s, instance_id, project, name, &wanted.endpoints)?;
    let hosts = converge_hosts(&s.prefix, project, name, &wanted.hosts)?;
    Ok(Reached { acl, hosts })
}

/// The container a change lands in: the development container, or the production Instance's live release (with its
/// release lock held). `None` when a production Instance has no release yet.
fn target(
    ctx: &Context,
    p: &Params,
) -> Result<Option<(String, String, Option<release::Live>)>, orbit_proto::ActionError> {
    match p.flavor.as_deref() {
        None => Ok(Some((
            project_of(&ctx.roles, p.instance_id)?,
            container_name(p.instance_id),
            None,
        ))),
        Some("production") => Ok(release::live(ctx, p.instance_id)?
            .map(|live| (live.project.clone(), live.name.clone(), Some(live)))),
        Some(other) => Err(format!("params.flavor {other:?} is not production").into()),
    }
}

/// [`change`]. A failure before the first byte of `.env` was written says so
/// ([`orbit_proto::instance::ENVIRONMENT_WRITTEN`]), so the Hub knows that the running app got nothing new.
pub fn connection_environment(
    ctx: &Context,
    params: &Value,
) -> Result<Value, orbit_proto::ActionError> {
    let mut written = false;
    change(ctx, params, &mut written).map_err(|error| unwritten(error, written))
}

/// `error` with what became of the environment, unless something of it may be `written`.
fn unwritten(error: orbit_proto::ActionError, written: bool) -> orbit_proto::ActionError {
    if written {
        return error;
    }
    let mut details = error.details().cloned().unwrap_or_else(|| json!({}));
    details[orbit_proto::instance::ENVIRONMENT_WRITTEN] = json!(false);
    error.with_details(details)
}

/// Params [`Params`]. Answers `{environment: {status, written, added, kept, unchanged, removed}, access, restarted}`:
/// key names, never a value. `status` is `changed`, `unchanged`, or `deferred` for a production Instance with no
/// release yet. `written` turns true before `.env` can change.
fn change(
    ctx: &Context,
    params: &Value,
    written: &mut bool,
) -> Result<Value, orbit_proto::ActionError> {
    let p: Params = parse(params)?;
    if !in_workspace(&p.application) {
        return Err("params.application must be inside the workspace".into());
    }
    dotenv_check(&p.environment.set, &p.environment.remove)?;
    check(&p.access)?;
    let s = &ctx.roles;
    let Some((project, name, _live)) = target(ctx, &p)? else {
        return Ok(json!({
            "environment": {"status": "deferred"},
            "access": {"changed": false, "acl": false, "hosts": false,
                "endpoints": p.access.endpoints.len()},
            "restarted": [],
        }));
    };
    let container =
        incus::instance(&project, &name)?.ok_or_else(|| format!("container {name} not found"))?;
    let access_only = p.environment.set.is_empty() && p.environment.remove.is_empty();
    if !access_only && container.status != "Running" {
        return Err(orbit_proto::ActionError::coded(
            "process.target_inactive",
            format_args!("container {name} is not running"),
        ));
    }

    let reached = converge(s, p.instance_id, &project, &name, &p.access)?;
    if p.restore_autostart && p.flavor.is_none() && container.status == "Running" {
        let _ = incus::set_boot_autostart(&project, &name, None)?;
    }

    if access_only {
        return Ok(json!({
            "environment": {"status": "unchanged"},
            "access": {"changed": reached.changed(), "acl": reached.acl, "hosts": reached.hosts,
                "endpoints": p.access.endpoints.len()},
            "restarted": [],
        }));
    }

    let (changed, report) = edit_env(
        &project,
        &name,
        &p.application,
        &p.environment.set,
        &p.environment.remove,
        written,
    )?;
    let restarted = if changed {
        refresh_for_role(s, &project, &name, &p.application, p.role)?
    } else {
        Vec::new()
    };
    let mut environment = serde_json::to_value(&report).map_err(|e| e.to_string())?;
    environment["status"] = json!(if changed { "changed" } else { "unchanged" });
    Ok(json!({
        "environment": environment,
        "access": {"changed": reached.changed(), "acl": reached.acl, "hosts": reached.hosts,
            "endpoints": p.access.endpoints.len()},
        "restarted": restarted,
    }))
}

/// Edits the container's `.env` in `application` with Orbit's `.env` editor and writes it back when it changed, keeping
/// its owner and mode. Answers whether it changed and what changed, by key name. `written` turns true before it can change.
fn edit_env(
    project: &str,
    name: &str,
    application: &str,
    set: &[Pair],
    remove: &[Written],
    written: &mut bool,
) -> Result<(bool, orbit_host::DotenvReport), String> {
    if set.is_empty() && remove.is_empty() {
        return Ok((false, orbit_host::DotenvReport::default()));
    }
    let file = format!("{application}/.env");
    let (bytes, owner) = incus::pull_file(project, name, &file)
        .map_err(|e| format!("env.configuration_invalid: {file}: {e}"))?
        .ok_or_else(|| format!("env.configuration_invalid: {file} is missing"))?;
    let (changed, report) = dotenv_edit(&bytes, set, remove)
        .map_err(|e| format!("env.configuration_invalid: {file}: {e}"))?;
    if let Some(content) = &changed {
        *written = true;
        push_file(
            project,
            name,
            &file,
            owner.uid,
            owner.gid,
            &owner.mode,
            content,
        )?;
    }
    Ok((changed.is_some(), report))
}

/// Attachment keys and network access sent on create and deploy. The agent applies them before steps and keeps them
/// out of the seed.
#[derive(Debug, Deserialize)]
pub(super) struct Attachments {
    /// Keys to write. Their values are secrets.
    environment: Vec<Pair>,
    access: Access,
}

impl Attachments {
    /// The keys' shape and the access, before the container.
    pub(super) fn check(&self) -> Result<(), String> {
        dotenv_check(&self.environment, &[])?;
        check(&self.access)
    }

    /// The lines [`apply`] wrote, as [`dotenv_edit`] removes them: a line changed since stays.
    fn written(&self) -> Vec<Written> {
        self.environment
            .iter()
            .map(|p| Written {
                key: p.key.clone(),
                fingerprint: format!(
                    "{:x}",
                    Sha256::digest(format!("{}={}", p.key, p.value).as_bytes())
                ),
            })
            .collect()
    }
}

/// Gives the development container `name` the attachments: its access, then their keys in `.env`. A repeat changes
/// nothing. Answers what changed, by key name.
pub(super) fn apply(
    s: &Settings,
    instance_id: u64,
    name: &str,
    application: &str,
    a: &Attachments,
) -> Result<Value, String> {
    let project = project_of(s, instance_id)?;
    let reached = converge(s, instance_id, &project, name, &a.access)?;
    let (changed, report) = edit_env(&project, name, application, &a.environment, &[], &mut false)?;
    let mut environment = serde_json::to_value(&report).map_err(|e| e.to_string())?;
    environment["status"] = json!(if changed { "changed" } else { "unchanged" });
    Ok(json!({
        "environment": environment,
        "access": {"changed": reached.changed(), "acl": reached.acl, "hosts": reached.hosts,
            "endpoints": a.access.endpoints.len()},
    }))
}

/// Takes the attachments out of the development container `name` again: the lines [`apply`] wrote leave `.env`, and
/// its access allows nothing, as a new Instance's.
pub(super) fn withdraw(
    s: &Settings,
    instance_id: u64,
    name: &str,
    application: &str,
    a: &Attachments,
) -> Result<(), String> {
    let project = project_of(s, instance_id)?;
    edit_env(&project, name, application, &[], &a.written(), &mut false)?;
    converge(s, instance_id, &project, name, &Access::default()).map(drop)
}

/// The order for the Instance's own ACL with one rule per attached server. With none it stays, allowing nothing: every
/// container of the Instance (its development container, or its preparation and every release) names it on its NIC, so
/// only the Instance's destroy deletes it.
fn own_acl_order(
    s: &Settings,
    instance_id: u64,
    endpoints: &BTreeSet<access::Endpoint>,
) -> AclRequest {
    AclRequest {
        project: "default".into(),
        name: access::instance_acl(s, instance_id),
        timeout_ms: 60_000,
        description: format!("Orbit: the servers Instance {instance_id} attached"),
        egress: access::instance_rules(endpoints),
        ..AclRequest::default()
    }
}

/// The order for the container's NIC: it names the guard and the Instance's own ACL, and every other key it holds stays
/// (a release's reserved `ipv4.address`). It is never removed.
fn nic_order(s: &Settings, instance_id: u64, project: &str, name: &str) -> DeviceRequest {
    DeviceRequest {
        project: project.into(),
        instance: name.into(),
        device: "eth0".into(),
        merge: true,
        timeout_ms: 60_000,
        config: Some(access::instance_nic(s, instance_id)),
        ..DeviceRequest::default()
    }
}

/// Ensures the Instance's own ACL ([`own_acl_order`]). Answers the number of changes.
pub(super) fn own_acl(
    s: &Settings,
    instance_id: u64,
    endpoints: &BTreeSet<access::Endpoint>,
) -> Result<u32, String> {
    orbit_incus::acl_ensure(&own_acl_order(s, instance_id, endpoints)).map_err(incus::incus_error)
}

/// The Instance's own ACL, then the container's NIC ([`nic_order`]). Answers whether anything
/// changed.
fn converge_acl(
    s: &Settings,
    instance_id: u64,
    project: &str,
    name: &str,
    endpoints: &BTreeSet<access::Endpoint>,
) -> Result<bool, String> {
    let gateway = access::bridge_gateway(s)?
        .ok_or("instance.host_unavailable: the node has no Instance bridge")?;
    let flavor = if project
        == crate::executor::roles::instances::project(
            s,
            crate::executor::roles::runtime::Flavor::Production,
        ) {
        crate::executor::roles::runtime::Flavor::Production
    } else {
        crate::executor::roles::runtime::Flavor::Development
    };
    let mut changes = access::guard_converge(s, flavor, gateway)?;
    changes += own_acl(s, instance_id, endpoints)?;
    changes += orbit_incus::device_ensure(&nic_order(s, instance_id, project, name))
        .map_err(incus::incus_error)?;
    Ok(changes > 0)
}

/// The hosts file with Orbit's managed lines replaced by `hosts`.
fn hosts_file(current: &str, prefix: &str, hosts: &BTreeSet<Host>) -> String {
    let marker = format!(" # {prefix}");
    let mut out: String = current
        .lines()
        .filter(|l| !l.ends_with(&marker))
        .map(|l| format!("{l}\n"))
        .collect();
    for h in hosts {
        out.push_str(&format!("{} {}{marker}\n", h.address, h.name));
    }
    out
}

fn converge_hosts(
    prefix: &str,
    project: &str,
    name: &str,
    hosts: &BTreeSet<Host>,
) -> Result<bool, String> {
    let (bytes, owner) = incus::pull_file(project, name, HOSTS)?
        .ok_or_else(|| format!("{HOSTS} is missing in {name}"))?;
    let current = String::from_utf8(bytes).map_err(|_| format!("{HOSTS} is not UTF-8"))?;
    let wanted = hosts_file(&current, prefix, hosts);
    if wanted == current {
        return Ok(false);
    }
    push_file(
        project,
        name,
        HOSTS,
        owner.uid,
        owner.gid,
        &owner.mode,
        wanted.as_bytes(),
    )?;
    Ok(true)
}

/// Removes Laravel's cached configuration (what `config:clear` removes) and restarts the Instance's
/// active `<prefix>-*.service` units, as Orbit's refresh does after a changed `.env`. Answers the
/// restarted unit names.
pub(super) fn refresh(
    s: &Settings,
    project: &str,
    name: &str,
    application: &str,
) -> Result<Vec<String>, String> {
    refresh_for_role(s, project, name, application, ReleaseRole::Combined)
}

pub(super) fn refresh_for_role(
    s: &Settings,
    project: &str,
    name: &str,
    application: &str,
    role: ReleaseRole,
) -> Result<Vec<String>, String> {
    refresh_on_for_role(&Local::default(), s, project, name, application, role)
}

pub(super) fn refresh_on(
    client: &Local,
    s: &Settings,
    project: &str,
    name: &str,
    application: &str,
) -> Result<Vec<String>, String> {
    refresh_on_for_role(client, s, project, name, application, ReleaseRole::Combined)
}

fn filter_refresh_units(units: Vec<String>, prefix: &str, role: ReleaseRole) -> Vec<String> {
    let web_unit = format!("{prefix}-frankenphp.service");
    match role {
        ReleaseRole::Worker => units.into_iter().filter(|u| u != &web_unit).collect(),
        ReleaseRole::Combined | ReleaseRole::Web => units,
    }
}

pub(super) fn refresh_on_for_role(
    client: &Local,
    s: &Settings,
    project: &str,
    name: &str,
    application: &str,
    role: ReleaseRole,
) -> Result<Vec<String>, String> {
    let run = |secs, argv: &[&str]| exec_private(client, project, name, "/", secs, argv);
    let cached = format!("{application}/bootstrap/cache/config.php");
    run(30, &["rm", "-f", "--", &cached])?;
    let pattern = format!("{}-*.service", s.prefix);
    let listed = run(
        30,
        &[
            "systemctl",
            "list-units",
            "--plain",
            "--no-legend",
            "--state=active",
            "--",
            &pattern,
        ],
    )?;
    let units: Vec<String> = String::from_utf8_lossy(&listed)
        .lines()
        .filter_map(|l| l.split_whitespace().next())
        .map(str::to_owned)
        .collect();
    let units = filter_refresh_units(units, &s.prefix, role);
    restart_changed("try-restart", 120, &units, run)?;
    Ok(units)
}

/// Restarts `units` with `verb` because their `.env` changed. systemd counts every start of a unit against its start
/// limit (five in ten seconds), the ones it is asked for included, and leaves a unit over it down for good. Several
/// keys set in a row are no crash loop, so each restart begins a new count. A unit that is gone by now has none.
pub(super) fn restart_changed(
    verb: &str,
    secs: u64,
    units: &[String],
    mut run: impl FnMut(u64, &[&str]) -> Result<Vec<u8>, String>,
) -> Result<(), String> {
    if units.is_empty() {
        return Ok(());
    }
    let command = |verb| {
        let mut argv = vec!["systemctl", verb, "--"];
        argv.extend(units.iter().map(String::as_str));
        argv
    };
    let _ = run(30, &command("reset-failed"));
    run(secs, &command(verb)).map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restarts_after_a_changed_env_never_count_towards_the_start_limit() {
        let units = ["orbit-frankenphp.service", "orbit-process-1-queue.service"].map(String::from);
        let mut calls = Vec::new();
        restart_changed("try-restart", 120, &units, |_, argv| {
            calls.push(argv.join(" "));
            // A unit that went away meanwhile is no reason to leave the others on the old values.
            if argv[1] == "reset-failed" {
                return Err("Unit orbit-process-1-queue.service not loaded.".into());
            }
            Ok(Vec::new())
        })
        .unwrap();
        assert_eq!(
            calls,
            [
                "systemctl reset-failed -- orbit-frankenphp.service orbit-process-1-queue.service",
                "systemctl try-restart -- orbit-frankenphp.service orbit-process-1-queue.service",
            ]
        );
        let failed = restart_changed("restart", 60, &units, |_, argv| match argv[1] {
            "restart" => Err("systemctl exited with 1".into()),
            _ => Ok(Vec::new()),
        });
        assert_eq!(failed.unwrap_err(), "systemctl exited with 1");
        restart_changed("restart", 60, &[], |_, _| panic!("nothing to restart")).unwrap();
    }

    #[test]
    fn access_only_attachments_do_not_need_a_dotenv_file() {
        assert_eq!(
            edit_env("unused", "unused", "/srv/workspace", &[], &[], &mut false).unwrap(),
            (false, orbit_host::DotenvReport::default())
        );
    }

    /// What a failure before the write tells the Hub survives the receipt, whatever the failure was. One that can come after it
    /// says nothing.
    #[test]
    fn a_failure_before_the_write_says_so_through_the_receipt() {
        let kind = orbit_proto::action::INSTANCE_CONNECTION_ENVIRONMENT;
        let told = |error: orbit_proto::ActionError| {
            let sent = crate::orders::finalize(uuid::Uuid::nil(), kind, Err(error));
            let wire = serde_json::to_vec(&sent).unwrap();
            let read: orbit_proto::ActionResult = serde_json::from_slice(&wire).unwrap();
            assert!(!read.ok);
            read.output
                .get(orbit_proto::instance::ENVIRONMENT_WRITTEN)
                .cloned()
        };
        // Refused by the checks, before any container is asked for.
        let ctx = crate::executor::tests::ctx();
        let params = json!({"instance_id": 7, "application": "/srv/workspace", "access": {},
            "environment": {"set": [{"key": "DB HOST", "value": "10.44.0.10"}]}});
        let refused = connection_environment(&ctx, &params).unwrap_err();
        assert_eq!(told(refused), Some(json!(false)));

        // No such container: the first read of `.env` fails.
        let set = [Pair {
            key: "DB_HOST".into(),
            value: "10.44.0.10".into(),
            instead_of: None,
        }];
        let mut written = false;
        let error = edit_env(
            "unused",
            "unused",
            "/srv/workspace",
            &set,
            &[],
            &mut written,
        )
        .unwrap_err();
        assert!(!written);
        assert_eq!(
            told(unwritten(error.clone().into(), false)),
            Some(json!(false))
        );
        assert_eq!(told(unwritten(error.into(), true)), None);
    }

    /// The lines a create's attachments wrote are found again by the Hub's fingerprint of `KEY=value`, so the
    /// seed's withdraw removes exactly them.
    #[test]
    fn attachments_remove_the_lines_they_wrote() {
        let a: Attachments = serde_json::from_value(json!({
            "environment": [{"key": "DB_PASSWORD", "value": "s3cret"}, {"key": "DB_PORT", "value": "5432"}],
            "access": {"endpoints": [{"address": "10.253.0.1", "port": 5432}]},
        }))
        .unwrap();
        a.check().unwrap();
        let file = b"APP_NAME=Shop\n";
        let (with, _) = dotenv_edit(file, &a.environment, &[]).unwrap();
        let with = with.unwrap();
        assert!(String::from_utf8_lossy(&with).contains("DB_PASSWORD=s3cret"));
        let (without, report) = dotenv_edit(&with, &[], &a.written()).unwrap();
        let without = String::from_utf8(without.unwrap()).unwrap();
        assert!(
            !without.contains("s3cret") && !without.contains("DB_"),
            "{without}"
        );
        assert_eq!(report.removed, ["DB_PASSWORD", "DB_PORT"]);
        let bad: Attachments = serde_json::from_value(json!({
            "environment": [{"key": "DB_PASSWORD", "value": "a\nb"}],
            "access": {},
        }))
        .unwrap();
        assert!(bad.check().is_err());
    }

    #[test]
    fn seed_omits_reverb_credentials_and_host_with_or_without_database() {
        let file = b"APP_NAME=Shop\n";
        let hosts = "127.0.0.1 localhost\n";
        for with_db in [false, true] {
            let mut a: Attachments = serde_json::from_value(json!({
                "environment": [{"key": "REVERB_APP_SECRET", "value": "test-reverb-secret"}],
                "access": {
                    "endpoints": [{"address": "10.253.0.1", "port": 8443}],
                    "hosts": [{"address": "10.253.0.1", "name": "reverb.orbit"}],
                },
            }))
            .unwrap();
            if with_db {
                a.environment.push(Pair {
                    key: "DB_PASSWORD".into(),
                    value: "test-db-secret".into(),
                    instead_of: None,
                });
                a.access.endpoints.insert(access::Endpoint {
                    address: "10.253.0.1".parse().unwrap(),
                    port: 5432,
                });
            }
            let (live_env, _) = dotenv_edit(file, &a.environment, &[]).unwrap();
            let live_env = live_env.unwrap();
            assert!(String::from_utf8_lossy(&live_env).contains("test-reverb-secret"));
            let (seed_env, _) = dotenv_edit(&live_env, &[], &a.written()).unwrap();
            assert_eq!(seed_env.unwrap(), file);
            let live_hosts = hosts_file(hosts, "orbit", &a.access.hosts);
            assert!(live_hosts.contains("reverb.orbit"));
            let seed_access = Access::default();
            assert_eq!(hosts_file(&live_hosts, "orbit", &seed_access.hosts), hosts);
            let settings = &crate::executor::tests::ctx().roles;
            assert!(
                own_acl_order(settings, 7, &seed_access.endpoints)
                    .egress
                    .is_empty()
            );
        }
    }

    #[test]
    fn access_is_checked_before_the_container() {
        let ok: Access = serde_json::from_value(json!({
            "endpoints": [{"address": "10.253.0.1", "port": 5432}],
            "hosts": [{"address": "10.253.0.1", "name": "reverb.orbit"}],
        }))
        .unwrap();
        assert!(check(&ok).is_ok());
        for bad in [
            json!({"endpoints": [{"address": "10.253.0.1", "port": 0}]}),
            json!({"hosts": [{"address": "10.253.0.1", "name": "Reverb.orbit"}]}),
            json!({"hosts": [{"address": "10.253.0.1", "name": "a b"}]}),
        ] {
            let wanted: Access = serde_json::from_value(bad.clone()).unwrap();
            assert!(check(&wanted).is_err(), "{bad}");
        }
        assert!(
            serde_json::from_value::<Access>(json!({"endpoints": [{"address": "::1", "port": 1}]}))
                .is_err()
        );
    }

    /// Detaching the last server empties the Instance's ACL and keeps it: a release or a copy may still name it, and the
    /// NIC keeps its reserved address. Nothing here removes the NIC or deletes the ACL.
    #[test]
    fn the_last_detach_empties_the_acl_and_keeps_the_nic() {
        let s = &crate::executor::tests::ctx().roles;
        let none = own_acl_order(s, 7, &BTreeSet::new());
        assert_eq!(none.state, orbit_incus::State::Present);
        assert_eq!(none.name, access::instance_acl(s, 7));
        assert!(none.egress.is_empty());
        let one = BTreeSet::from([access::Endpoint {
            address: "10.0.0.7".parse().unwrap(),
            port: 5432,
        }]);
        assert_eq!(own_acl_order(s, 7, &one).egress[0].destination, "10.0.0.7");

        let nic = nic_order(s, 7, "orbit-releases", "instance-7-abc");
        assert_eq!(nic.state, orbit_incus::State::Present);
        assert!(nic.merge, "the NIC keeps ipv4.address and its other keys");
        assert!(
            nic.config
                .as_ref()
                .expect("NIC configuration")
                .get("ipv4.address")
                .is_none()
        );
        assert_eq!(
            nic.config.as_ref().expect("NIC configuration")["security.acls"],
            format!("{},{}", access::guard_acl(s), access::instance_acl(s, 7))
        );
    }

    #[test]
    fn hosts_keep_foreign_lines_and_replace_orbits() {
        let current = "127.0.0.1 localhost\n10.0.0.9 reverb.orbit # orbit\n10.1.1.1 db.example\n";
        let hosts = BTreeSet::from([Host {
            address: "10.253.0.1".parse().unwrap(),
            name: "reverb.orbit".into(),
        }]);
        assert_eq!(
            hosts_file(current, "orbit", &hosts),
            "127.0.0.1 localhost\n10.1.1.1 db.example\n10.253.0.1 reverb.orbit # orbit\n"
        );
        assert_eq!(
            hosts_file(current, "orbit", &BTreeSet::new()),
            "127.0.0.1 localhost\n10.1.1.1 db.example\n"
        );
        // Another install's lines stay.
        assert_eq!(
            hosts_file(
                "10.0.0.9 reverb.orbit # orbit\n",
                "orbit-alt",
                &BTreeSet::new()
            ),
            "10.0.0.9 reverb.orbit # orbit\n"
        );
    }

    #[test]
    fn a_production_change_waits_for_its_first_release() {
        let ctx = crate::executor::tests::ctx();
        let params = |flavor: &str| {
            json!({"flavor": flavor, "instance_id": u64::MAX, "application": "/srv/workspace",
                "environment": {
                    "set": [{"key": "DB_HOST", "value": "10.0.0.7"}],
                    "remove": [{"key": "DB_PORT", "fingerprint": "0".repeat(64), "extra": true}],
                },
                "access": {"endpoints": [{"address": "10.0.0.7", "port": 5432}]}})
        };
        // No release folder, so nothing serves: the first release writes the keys from its plan.
        assert_eq!(
            connection_environment(&ctx, &params("production")).unwrap(),
            json!({"environment": {"status": "deferred"},
                "access": {"changed": false, "acl": false, "hosts": false, "endpoints": 1},
                "restarted": []})
        );
        let err = connection_environment(&ctx, &params("staging")).unwrap_err();
        assert!(err.message().contains("params.flavor"), "{err}");
    }

    #[test]
    fn values_stay_out_of_errors() {
        let ctx = crate::executor::tests::ctx();
        let err = connection_environment(
            &ctx,
            &json!({"instance_id": 1, "application": "/srv/workspace",
                "environment": {"set": [{"key": "DB_PASSWORD", "value": "s3cret\n"}]}, "access": {}}),
        )
        .unwrap_err();
        assert!(!err.message().contains("s3cret"), "{err}");
        let err = connection_environment(
            &ctx,
            &json!({"instance_id": 1, "application": "/etc",
                "environment": {"set": []}, "access": {}}),
        )
        .unwrap_err();
        assert!(err.message().contains("inside the workspace"), "{err}");
    }

    #[test]
    fn worker_role_refresh_skips_frankenphp_unit() {
        let active = vec![
            "orbit-frankenphp.service".to_owned(),
            "orbit-process-1-horizon.service".to_owned(),
            "orbit-process-2-ssr.service".to_owned(),
        ];
        assert_eq!(
            filter_refresh_units(active.clone(), "orbit", ReleaseRole::Worker),
            vec![
                "orbit-process-1-horizon.service".to_owned(),
                "orbit-process-2-ssr.service".to_owned(),
            ]
        );
        assert_eq!(
            filter_refresh_units(active.clone(), "orbit", ReleaseRole::Combined),
            active
        );
    }
}
