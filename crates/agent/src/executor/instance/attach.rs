//! `instance.connection_environment`: what an Instance's attached databases and websocket app need in its container, as
//! Orbit's `instance:database:add` and `instance:websocket:add` open the path (`incus.acl.ensure`, the hosts line) and
//! write `.env`:
//!
//! 1. The container's access ([`Access`], the whole desired set each time):
//!    - its own network ACL with one rule per attached server ([`access::instance_acl`]), on its NIC beside the guard
//!      ACL. With no server left the ACL allows nothing; the NIC keeps it and every other key, such as a release's
//!      reserved address. The ACL is shared by every container of the Instance, so only the Instance's destroy deletes
//!      it.
//!    - Orbit's managed lines in `/etc/hosts` (`<address> <name> # <prefix>`), such as `reverb.orbit`.
//!    - the certificate authorities it trusts for those names, as `/usr/local/share/ca-certificates/<prefix>-<name>.crt`.
//! 2. The keys in `.env`, changed in place by Orbit's `.env` editor ([`orbit_host::dotenv_edit`]); the lines Orbit wrote for keys
//!    that left go. The file keeps its owner and mode; a link or any other entry that is not a regular file is refused.
//! 3. When `.env` changed: Laravel's cached configuration goes and the Instance's running units restart.
//!
//! A production Instance (`"flavor": "production"`) changes its live release container, under the release lock. With no
//! release serving yet, the node changes nothing (`"status": "deferred"`): every release build applies the same access
//! and `.env` from the Gateway's plan ([`converge`]), as Orbit's stored keys are the source for the next release.

use std::collections::BTreeSet;
use std::net::Ipv4Addr;

use serde::Deserialize;
use serde_json::{Value, json};

use sha2::{Digest as _, Sha256};

use super::incus;
use super::incus::{exec, push_file};
use super::release;
use super::{Context, container_name, in_workspace, parse, project};
use crate::executor::roles::{Settings, access, egress};
use orbit_host::{DotenvPair as Pair, DotenvWritten as Written, dotenv_check, dotenv_edit};

#[derive(Debug, Deserialize)]
struct Params {
    /// `production` for a production Instance; absent for a development container.
    #[serde(default)]
    flavor: Option<String>,
    instance_id: u64,
    /// The application folder, which holds `.env`.
    application: String,
    environment: Environment,
    access: Access,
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
#[serde(deny_unknown_fields)]
pub(super) struct Access {
    #[serde(default)]
    endpoints: BTreeSet<access::Endpoint>,
    #[serde(default)]
    hosts: BTreeSet<Host>,
    #[serde(default)]
    trust: Vec<Trust>,
}

/// One managed `/etc/hosts` line.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(deny_unknown_fields)]
struct Host {
    address: Ipv4Addr,
    name: String,
}

/// One certificate authority the container trusts, in PEM.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Trust {
    name: String,
    certificate: String,
}

const HOSTS: &str = "/etc/hosts";
const CA_DIR: &str = "/usr/local/share/ca-certificates";

/// A trust name: lowercase letters, digits and inner hyphens, at most 40.
fn valid_trust_name(name: &str) -> bool {
    (1..=40).contains(&name.len())
        && !name.starts_with('-')
        && !name.ends_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// One or more PEM certificates and nothing else, at most 16 KiB.
fn valid_certificate(pem: &str) -> bool {
    pem.len() <= 16 * 1024
        && pem.starts_with("-----BEGIN CERTIFICATE-----\n")
        && pem.trim_end().ends_with("-----END CERTIFICATE-----")
        && pem.bytes().all(|b| b == b'\n' || (0x20..0x7f).contains(&b))
}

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
    let mut names = BTreeSet::new();
    for t in &wanted.trust {
        if !valid_trust_name(&t.name) || !names.insert(&t.name) {
            return Err(format!("access trust {:?} is invalid or repeated", t.name));
        }
        if !valid_certificate(&t.certificate) {
            return Err(format!("access trust {} is not a PEM certificate", t.name));
        }
    }
    Ok(())
}

/// What a change reaches on the node, after [`converge`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Reached {
    pub acl: bool,
    pub hosts: bool,
    pub trust: bool,
    pub proxy: bool,
}

impl Reached {
    pub fn changed(self) -> bool {
        self.acl || self.hosts || self.trust || self.proxy
    }
}

/// Composes the container's `NO_PROXY` / `no_proxy` bypass list from the bridge `gateway`, its
/// attached endpoint hosts, and its private hostnames (`InstanceNodeServiceTargets::proxyEnvironment`).
pub(super) fn compose_access_no_proxy(gateway: &str, wanted: &Access) -> String {
    let hosts: Vec<String> = wanted
        .endpoints
        .iter()
        .map(|e| e.address.to_string())
        .chain(wanted.hosts.iter().map(|h| h.address.to_string()))
        .collect();
    let names: Vec<&str> = wanted.hosts.iter().map(|h| h.name.as_str()).collect();
    egress::compose_no_proxy(gateway, hosts.iter().map(String::as_str), names)
}

/// Checks `wanted` and converges the container's access to it: its own ACL and NIC, the managed
/// hosts lines, the trusted authorities, and its `NO_PROXY` / `no_proxy` bypass (container config,
/// systemd/profile drop-ins, and live systemd manager environment). The release build calls it for
/// every release container it installs.
pub(super) fn converge(
    s: &Settings,
    instance_id: u64,
    project: &str,
    name: &str,
    wanted: &Access,
) -> Result<Reached, String> {
    check(wanted)?;
    let (acl, gateway) = converge_acl(s, instance_id, project, name, &wanted.endpoints)?;
    let hosts = converge_hosts(&s.prefix, project, name, &wanted.hosts)?;
    let trust = converge_trust(&s.prefix, project, name, &wanted.trust)?;
    let no_proxy = compose_access_no_proxy(&gateway.to_string(), wanted);
    let proxy = egress::converge_container_proxy(&s.prefix, project, name, &no_proxy, true)?;
    Ok(Reached {
        acl,
        hosts,
        trust,
        proxy,
    })
}

/// The container a change lands in: the development container, or the production Instance's live release (with its
/// release lock held). `None` when a production Instance has no release yet.
fn target(
    ctx: &Context,
    p: &Params,
) -> Result<Option<(String, String, Option<release::Live>)>, String> {
    match p.flavor.as_deref() {
        None => Ok(Some((
            project(&ctx.roles),
            container_name(p.instance_id),
            None,
        ))),
        Some("production") => Ok(release::live(ctx, p.instance_id)?
            .map(|live| (live.project.clone(), live.name.clone(), Some(live)))),
        Some(other) => Err(format!("params.flavor {other:?} is not production")),
    }
}

/// Params [`Params`]. Answers `{environment: {status, written, added, kept, unchanged, removed}, access, restarted}`:
/// key names, never a value. `status` is `changed`, `unchanged`, or `deferred` for a production Instance with no
/// release yet.
pub fn connection_environment(ctx: &Context, params: &Value) -> Result<Value, String> {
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
            "access": {"changed": false, "acl": false, "hosts": false, "trust": false, "proxy": false,
                "endpoints": p.access.endpoints.len()},
            "restarted": [],
        }));
    };
    let container =
        incus::instance(&project, &name)?.ok_or_else(|| format!("container {name} not found"))?;
    if container.status != "Running" {
        return Err(format!(
            "process.target_inactive: container {name} is not running"
        ));
    }

    let reached = converge(s, p.instance_id, &project, &name, &p.access)?;

    let (changed, report) = edit_env(
        &project,
        &name,
        &p.application,
        &p.environment.set,
        &p.environment.remove,
    )?;
    let mut restarted = Vec::new();
    if changed {
        restarted = refresh(s, &project, &name, &p.application)?;
    } else if reached.proxy {
        restarted =
            egress::refresh_container_units(&s.prefix, &s.conn_deferrals(), &project, &name)?;
    }
    let mut environment = serde_json::to_value(&report).map_err(|e| e.to_string())?;
    environment["status"] = json!(if changed { "changed" } else { "unchanged" });
    Ok(json!({
        "environment": environment,
        "access": {"changed": reached.changed(), "acl": reached.acl, "hosts": reached.hosts,
            "trust": reached.trust, "proxy": reached.proxy, "endpoints": p.access.endpoints.len()},
        "restarted": restarted,
    }))
}

/// Edits the container's `.env` in `application` with Orbit's `.env` editor and writes it back when it changed, keeping
/// its owner and mode. Answers whether it changed and what changed, by key name.
fn edit_env(
    project: &str,
    name: &str,
    application: &str,
    set: &[Pair],
    remove: &[Written],
) -> Result<(bool, orbit_host::DotenvReport), String> {
    let file = format!("{application}/.env");
    let (bytes, owner) = incus::pull_file(project, name, &file)
        .map_err(|e| format!("env.configuration_invalid: {file}: {e}"))?
        .ok_or_else(|| format!("env.configuration_invalid: {file} is missing"))?;
    let (changed, report) = dotenv_edit(&bytes, set, remove)
        .map_err(|e| format!("env.configuration_invalid: {file}: {e}"))?;
    if let Some(content) = &changed {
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

/// The databases `instance.create` attaches: their keys in `.env` and the container's access. They reach the
/// development container before its setup steps ([`apply`]) and stay out of its seed ([`withdraw`]).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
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
    let project = project(s);
    let reached = converge(s, instance_id, &project, name, &a.access)?;
    let (changed, report) = edit_env(&project, name, application, &a.environment, &[])?;
    let mut environment = serde_json::to_value(&report).map_err(|e| e.to_string())?;
    environment["status"] = json!(if changed { "changed" } else { "unchanged" });
    Ok(json!({
        "environment": environment,
        "access": {"changed": reached.changed(), "acl": reached.acl, "hosts": reached.hosts,
            "trust": reached.trust, "proxy": reached.proxy, "endpoints": a.access.endpoints.len()},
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
    let project = project(s);
    edit_env(&project, name, application, &[], &a.written())?;
    converge(s, instance_id, &project, name, &Access::default()).map(drop)
}

/// The order for the Instance's own ACL with one rule per attached server. With none it stays, allowing nothing: every
/// container of the Instance (its development container, or its preparation and every release) names it on its NIC, so
/// only the Instance's destroy deletes it.
fn own_acl_order(s: &Settings, instance_id: u64, endpoints: &BTreeSet<access::Endpoint>) -> Value {
    json!({
        "project": "default", "name": access::instance_acl(s, instance_id), "state": "present",
        "timeout_ms": 60_000,
        "description": format!("Orbit: the servers Instance {instance_id} attached"),
        "egress": access::instance_rules(endpoints),
    })
}

/// The order for the container's NIC: it names the guard and the Instance's own ACL, and every other key it holds stays
/// (a release's reserved `ipv4.address`). It is never removed.
fn nic_order(s: &Settings, instance_id: u64, project: &str, name: &str) -> Value {
    json!({
        "project": project, "instance": name, "device": "eth0", "state": "present", "merge": true,
        "timeout_ms": 60_000, "config": access::instance_nic(s, instance_id),
    })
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
/// changed and the bridge gateway IPv4 address.
fn converge_acl(
    s: &Settings,
    instance_id: u64,
    project: &str,
    name: &str,
    endpoints: &BTreeSet<access::Endpoint>,
) -> Result<(bool, Ipv4Addr), String> {
    let gateway = access::bridge_gateway(s)?
        .ok_or("instance.host_unavailable: the node has no Instance bridge")?;
    let guard = access::guard_acl(s);
    let flavor = if project
        == crate::executor::roles::instances::project(
            s,
            crate::executor::roles::runtime::Flavor::Production,
        ) {
        crate::executor::roles::runtime::Flavor::Production
    } else {
        crate::executor::roles::runtime::Flavor::Development
    };
    let mut changes = access::guard_ensure(&guard, &access::bridge_ports(s, flavor), gateway)?;
    changes += own_acl(s, instance_id, endpoints)?;
    changes += orbit_incus::device_ensure(&nic_order(s, instance_id, project, name))
        .map_err(incus::incus_error)?;
    Ok((changes > 0, gateway))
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

fn converge_trust(
    prefix: &str,
    project: &str,
    name: &str,
    trust: &[Trust],
) -> Result<bool, String> {
    let path = |n: &str| format!("{CA_DIR}/{prefix}-{n}.crt");
    let pattern = format!("{prefix}-*.crt");
    let listed = exec(
        project,
        name,
        30,
        &[
            "find",
            CA_DIR,
            "-maxdepth",
            "1",
            "-name",
            &pattern,
            "-printf",
            "%f\n",
        ],
    )?;
    let wanted: BTreeSet<String> = trust
        .iter()
        .map(|t| format!("{prefix}-{}.crt", t.name))
        .collect();
    let mut changed = false;
    for file in listed.lines().filter(|f| !wanted.contains(*f)) {
        incus::remove_file(project, name, &format!("{CA_DIR}/{file}"))?;
        changed = true;
    }
    for t in trust {
        let at = path(&t.name);
        let same = incus::pull_file(project, name, &at)?
            .is_some_and(|(bytes, _)| bytes == t.certificate.as_bytes());
        if !same {
            push_file(project, name, &at, 0, 0, "0644", t.certificate.as_bytes())?;
            changed = true;
        }
    }
    if changed {
        exec(project, name, 120, &["update-ca-certificates", "--fresh"])?;
    }
    Ok(changed)
}

/// Removes Laravel's cached configuration (what `config:clear` removes) and restarts the Instance's running units, as
/// Orbit's refresh does after a changed `.env`. Answers the restarted units.
pub(super) fn refresh(
    s: &Settings,
    project: &str,
    name: &str,
    application: &str,
) -> Result<Vec<String>, String> {
    let cached = format!("{application}/bootstrap/cache/config.php");
    exec(project, name, 30, &["rm", "-f", "--", &cached])?;
    egress::refresh_container_units(&s.prefix, &s.conn_deferrals(), project, name)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PEM: &str = "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n";

    /// The lines a create's attachments wrote are found again by the Gateway's fingerprint of `KEY=value`, so the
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
    fn access_is_checked_before_the_container() {
        let ok: Access = serde_json::from_value(json!({
            "endpoints": [{"address": "10.253.0.1", "port": 5432}],
            "hosts": [{"address": "10.253.0.1", "name": "reverb.orbit"}],
            "trust": [{"name": "reverb", "certificate": PEM}],
        }))
        .unwrap();
        assert!(check(&ok).is_ok());
        for bad in [
            json!({"endpoints": [{"address": "10.253.0.1", "port": 0}]}),
            json!({"hosts": [{"address": "10.253.0.1", "name": "Reverb.orbit"}]}),
            json!({"hosts": [{"address": "10.253.0.1", "name": "a b"}]}),
            json!({"trust": [{"name": "../x", "certificate": PEM}]}),
            json!({"trust": [{"name": "reverb", "certificate": "x"}]}),
            json!({"trust": [{"name": "r", "certificate": PEM}, {"name": "r", "certificate": PEM}]}),
        ] {
            let wanted: Access = serde_json::from_value(bad.clone()).unwrap();
            assert!(check(&wanted).is_err(), "{bad}");
        }
        assert!(
            serde_json::from_value::<Access>(json!({"endpoints": [{"address": "::1", "port": 1}]}))
                .is_err()
        );
        assert!(serde_json::from_value::<Access>(json!({"paths": []})).is_err());
    }

    /// Detaching the last server empties the Instance's ACL and keeps it: a release or a copy may still name it, and the
    /// NIC keeps its reserved address. Nothing here removes the NIC or deletes the ACL.
    #[test]
    fn the_last_detach_empties_the_acl_and_keeps_the_nic() {
        let s = &crate::executor::tests::ctx().roles;
        let none = own_acl_order(s, 7, &BTreeSet::new());
        assert_eq!(none["state"], "present");
        assert_eq!(none["name"], access::instance_acl(s, 7));
        assert_eq!(none["egress"], json!([]));
        let one = BTreeSet::from([access::Endpoint {
            address: "10.0.0.7".parse().unwrap(),
            port: 5432,
        }]);
        assert_eq!(
            own_acl_order(s, 7, &one)["egress"][0]["destination"],
            "10.0.0.7"
        );

        let nic = nic_order(s, 7, "orbit-releases", "instance-7-abc");
        assert_eq!(nic["state"], "present");
        assert_eq!(
            nic["merge"], true,
            "the NIC keeps ipv4.address and its other keys"
        );
        assert!(nic["config"].get("ipv4.address").is_none());
        assert_eq!(
            nic["config"]["security.acls"],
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
                "orbit-omega",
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
                "environment": {"set": [{"key": "DB_HOST", "value": "10.0.0.7"}]},
                "access": {"endpoints": [{"address": "10.0.0.7", "port": 5432}]}})
        };
        // No release folder, so nothing serves: the first release writes the keys from its plan.
        assert_eq!(
            connection_environment(&ctx, &params("production")).unwrap(),
            json!({"environment": {"status": "deferred"},
                "access": {"changed": false, "acl": false, "hosts": false, "trust": false, "proxy": false, "endpoints": 1},
                "restarted": []})
        );
        let err = connection_environment(&ctx, &params("staging")).unwrap_err();
        assert!(err.contains("params.flavor"), "{err}");
    }

    #[test]
    fn params_check_members_and_values_stay_out_of_errors() {
        // The order ignores a field it does not know; the access it grants refuses one.
        assert!(
            parse::<Params>(&json!({"instance_id": 1, "application": "/srv/workspace",
            "environment": {"set": []}, "access": {}, "x": 1}))
            .is_ok()
        );
        let err = parse::<Params>(&json!({"instance_id": 1, "application": "/srv/workspace",
            "environment": {"set": []}, "access": {"x": 1}}))
        .unwrap_err();
        assert!(err.contains("unknown field"), "{err}");
        let ctx = crate::executor::tests::ctx();
        let err = connection_environment(
            &ctx,
            &json!({"instance_id": 1, "application": "/srv/workspace",
                "environment": {"set": [{"key": "DB_PASSWORD", "value": "s3cret\n"}]}, "access": {}}),
        )
        .unwrap_err();
        assert!(!err.contains("s3cret"), "{err}");
        let err = connection_environment(
            &ctx,
            &json!({"instance_id": 1, "application": "/etc",
                "environment": {"set": []}, "access": {}}),
        )
        .unwrap_err();
        assert!(err.contains("inside the workspace"), "{err}");
    }

    #[test]
    fn attach_composes_no_proxy_for_websocket_and_remote_database_and_parses_managed_hosts() {
        let access: Access = serde_json::from_value(json!({
            "endpoints": [
                {"address": "10.253.2.1", "port": 8443},
                {"address": "10.44.0.8", "port": 5432},
            ],
            "hosts": [
                {"address": "10.253.2.1", "name": "reverb.omega"},
            ],
            "trust": [{"name": "reverb", "certificate": PEM}],
        }))
        .unwrap();
        assert_eq!(
            compose_access_no_proxy("10.253.2.1", &access),
            "localhost,127.0.0.1,::1,10.253.2.1,10.44.0.8,reverb.omega"
        );
        // Detaching everything returns to the base NO_PROXY with the bridge gateway.
        assert_eq!(
            compose_access_no_proxy("10.253.2.1", &Access::default()),
            "localhost,127.0.0.1,::1,10.253.2.1"
        );

        let hosts_text = "127.0.0.1 localhost\n10.253.2.1 reverb.omega # orbit-omega\n10.0.0.9 reverb.orbit # orbit\n";
        assert_eq!(
            egress::managed_hosts_entries(hosts_text, "orbit-omega"),
            vec![("10.253.2.1".to_owned(), "reverb.omega".to_owned())]
        );

        let no_proxy = "localhost,127.0.0.1,::1,10.253.2.1,reverb.omega";
        assert!(!egress::manager_env_matches(
            "NO_PROXY=localhost,127.0.0.1\nno_proxy=localhost,127.0.0.1\n",
            no_proxy
        ));
        assert!(egress::manager_env_matches(
            &format!("PATH=/usr/bin\nNO_PROXY={no_proxy}\nno_proxy={no_proxy}\n"),
            no_proxy
        ));

        // Composed NO_PROXY (including ::1, remote DB IP, and reverb.omega) is accepted by
        // orbit_incus::config_ensure and patches an existing container idempotently.
        let fake = orbit_incus::fake::Fake::new();
        fake.insert(
            "/1.0/instances/instance-7?project=omega-instances",
            json!({
                "name": "instance-7",
                "config": {"environment.NO_PROXY": "localhost,127.0.0.1"}
            }),
        );
        let composed = compose_access_no_proxy("10.253.2.1", &access);
        let req = json!({
            "socket": fake.socket(),
            "project": "omega-instances",
            "instance": "instance-7",
            "config": {
                "environment.NO_PROXY": composed,
                "environment.no_proxy": composed,
            },
            "timeout_ms": 5_000,
        });
        assert_eq!(orbit_incus::config_ensure(&req), Ok(1));
        assert_eq!(orbit_incus::config_ensure(&req), Ok(0));
        let doc = fake
            .doc("/1.0/instances/instance-7?project=omega-instances")
            .expect("instance");
        assert_eq!(
            doc["config"]["environment.NO_PROXY"],
            "localhost,127.0.0.1,::1,10.253.2.1,10.44.0.8,reverb.omega"
        );
        assert_eq!(
            doc["config"]["environment.no_proxy"],
            "localhost,127.0.0.1,::1,10.253.2.1,10.44.0.8,reverb.omega"
        );
    }
}
