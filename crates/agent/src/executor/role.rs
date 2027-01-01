//! `role.add` and `role.remove`: the node takes on or drops a role.
//!
//! The steps of each role live in [`super::roles`]. The agent records each role it installed
//! as a file under `/var/lib/<prefix>/agent/roles/`, so a removal keeps the parts another
//! installed role still uses. The file holds the plan digest of the role's last successful apply
//! ([`roles::check::plan_digest`]), so a converge can skip a role whose steps did not change. One
//! role action runs at a time on a node: each holds the
//! exclusive lock `/var/lib/<prefix>/agent/roles.lock` (`orbit-host`'s `lock_exclusive`), as
//! apt, Caddy and the role records are shared.

use std::fs;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use orbit_proto::{ActionError, is_role};
use serde::Deserialize as _;
use serde_json::{Value, json};

use super::{
    Context,
    roles::{self, Settings, Step, check},
};

// An interrupted teardown must stay disabled when the agent starts again.
const REMOVING: &str = "removing";

/// Parses optional `params.settings` as validated [`orbit_proto::RoleSettings`].
pub(crate) fn parse_settings(params: &Value) -> Result<Option<orbit_proto::RoleSettings>, String> {
    match params.get("settings") {
        None | Some(Value::Null) => Ok(None),
        Some(val) => {
            let rs: orbit_proto::RoleSettings = serde_json::from_value(val.clone())
                .map_err(|e| format!("invalid settings: {e}"))?;
            rs.validate()
                .map_err(|e| format!("invalid settings: {e}"))?;
            Ok(Some(rs))
        }
    }
}

/// Parses optional `params.pki`: the Fleet Root CA and this node's intermediate the Hub sends a node that serves
/// sites.
pub(crate) fn parse_pki(params: &Value) -> Result<Option<orbit_proto::pki::NodePki>, String> {
    match params.get("pki") {
        None | Some(Value::Null) => Ok(None),
        Some(val) => orbit_proto::pki::NodePki::deserialize(val)
            .map(Some)
            .map_err(|_| "invalid pki: expected root, intermediate and key".into()),
    }
}

/// Replaces `<state>/role-settings.json` as a whole with `settings` (or empty defaults when
/// omitted) while the caller holds the role lock, and returns the resulting effective settings
/// with no fallback to startup values for `RoleSettings`-owned fields.
pub(crate) fn resolve_settings(
    base: &Settings,
    settings: Option<orbit_proto::RoleSettings>,
) -> Result<Settings, String> {
    let rs = settings.unwrap_or_default();
    let rs = rs.without_retired();
    base.save_role_settings(&rs)?;
    Ok(base.with_role_settings(&rs))
}

/// Parses optional `params.runtimes`: the PHP and Bun minors the Hub sums for the node's Instances.
pub(crate) fn parse_runtimes(
    params: &Value,
) -> Result<Option<orbit_proto::runtimes::NodeRuntimes>, String> {
    match params.get("runtimes") {
        None | Some(Value::Null) => Ok(None),
        Some(val) => orbit_proto::runtimes::NodeRuntimes::deserialize(val)
            .map(Some)
            .map_err(|e| format!("invalid runtimes: {e}")),
    }
}

/// Parses optional `params.conn_server`: the dynamic Conn Server pin the Hub sends.
pub(crate) fn parse_conn_server(
    params: &Value,
) -> Result<Option<orbit_proto::conn_server::ConnServerPin>, String> {
    match params.get("conn_server") {
        None | Some(Value::Null) => Ok(None),
        Some(val) => {
            let pin = orbit_proto::conn_server::ConnServerPin::deserialize(val)
                .map_err(|e| format!("invalid conn_server: {e}"))?;
            pin.validate()
                .map_err(|e| format!("invalid conn_server: {e}"))?;
            Ok(Some(pin))
        }
    }
}

/// Parses optional `params.provider_clis`: the provider CLI releases the Hub approved. The error never echoes a URL.
pub(crate) fn parse_provider_clis(
    params: &Value,
) -> Result<Option<orbit_proto::provider_cli::ApprovedSet>, String> {
    match params.get("provider_clis") {
        None | Some(Value::Null) => Ok(None),
        Some(val) => {
            let set = orbit_proto::provider_cli::ApprovedSet::deserialize(val)
                .map_err(|_| "invalid provider_clis: expected the four known CLIs".to_owned())?;
            set.validate()
                .map_err(|e| format!("invalid provider_clis: {e}"))?;
            Ok(Some(set))
        }
    }
}

/// Parses optional `params.nats`: the broker config the Hub sends the `nats` node in its sealed orders. The error never
/// echoes the payload, which holds the WebSocket leaf's private key.
pub(crate) fn parse_broker(
    params: &Value,
) -> Result<Option<orbit_proto::nats::BrokerConfig>, String> {
    match params.get("nats") {
        None | Some(Value::Null) => Ok(None),
        Some(val) => orbit_proto::nats::BrokerConfig::deserialize(val)
            .map(Some)
            .map_err(|_| "invalid nats: expected the Hub's broker config".into()),
    }
}

/// Parses optional `params.bus`: the build and config of the message bus the Hub sends the `bus` node in its sealed orders.
/// The error never echoes the payload, which holds the server's private key.
pub(crate) fn parse_bus(params: &Value) -> Result<Option<orbit_proto::bus_role::BusRole>, String> {
    Option::deserialize(&params["bus"])
        .map_err(|_| "invalid bus: expected the message bus's build and config".into())
}

/// Parses optional `params.mail_target`: the active `mail-dev` holder's SMTP listener.
fn parse_mail_target(params: &Value) -> Result<Option<orbit_proto::MailTarget>, String> {
    Option::deserialize(&params["mail_target"]).map_err(|e| format!("invalid mail_target: {e}"))
}

/// Parses `KEY=VALUE` lines from a systemd `EnvironmentFile` (such as `/etc/<prefix>/agent.env`).
/// Blank lines and `#` comments are skipped; matching surrounding single or double quotes around
/// `VALUE` are stripped.
pub fn parse_env_file(contents: &str) -> std::collections::BTreeMap<String, String> {
    let mut map = std::collections::BTreeMap::new();
    for raw in contents.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if key.is_empty() {
            continue;
        }
        let value = value.trim();
        let unquoted = value
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .or_else(|| value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
            .unwrap_or(value);
        map.insert(key.to_owned(), unquoted.to_owned());
    }
    map
}

/// Builds [`orbit_proto::RoleSettings`] from legacy `ORBIT_*` environment values so an agent
/// upgraded on a node without `<state>/role-settings.json` preserves its `agent.env` overrides.
/// Fields equal to Orbit's defaults are omitted.
pub fn role_settings_from_env<F>(get: F) -> Result<orbit_proto::RoleSettings, String>
where
    F: Fn(&str) -> Option<String>,
{
    use orbit_proto::role_settings::{DEFAULT_CADDY_HTTP_PORT, DEFAULT_CADDY_HTTPS_PORT};
    let opt = |name: &str| get(name).filter(|v| !v.is_empty());
    let port = |name: &str, default: u16| -> Result<Option<u16>, String> {
        let Some(raw) = opt(name) else {
            return Ok(None);
        };
        let parsed = raw
            .parse::<u16>()
            .ok()
            .filter(|&p| p > 0)
            .ok_or_else(|| format!("{name} must be a port number"))?;
        Ok((parsed != default).then_some(parsed))
    };
    let zfs_arc_max = match opt("ORBIT_ZFS_ARC_MAX") {
        Some(raw) => Some(
            raw.parse::<u64>()
                .map_err(|_| "ORBIT_ZFS_ARC_MAX must be a byte count".to_owned())?,
        ),
        None => None,
    };
    let release_pool_size = match opt("ORBIT_RELEASE_POOL_SIZE") {
        Some(raw) => Some(
            raw.parse::<u64>()
                .map_err(|_| "ORBIT_RELEASE_POOL_SIZE must be a byte count".to_owned())?,
        ),
        None => None,
    };
    let rs = orbit_proto::RoleSettings {
        caddy_http_port: port("ORBIT_HTTP_PORT", DEFAULT_CADDY_HTTP_PORT)?,
        caddy_https_port: port("ORBIT_HTTPS_PORT", DEFAULT_CADDY_HTTPS_PORT)?,
        instance_project: opt("ORBIT_INSTANCE_PROJECT"),
        instance_pool: opt("ORBIT_INSTANCE_POOL"),
        zfs_parent_dataset: opt("ORBIT_ZFS_PARENT_DATASET"),
        zfs_arc_max,
        release_pool_size,
        mailpit_smtp_port: None,
        mailpit_ui_port: None,
        varnish_port: port(
            "ORBIT_VARNISH_PORT",
            orbit_proto::role_settings::DEFAULT_VARNISH_PORT,
        )?,
        varnish_admin_port: port(
            "ORBIT_VARNISH_ADMIN_PORT",
            orbit_proto::role_settings::DEFAULT_VARNISH_ADMIN_PORT,
        )?,
        varnish_origin_port: port(
            "ORBIT_VARNISH_ORIGIN_PORT",
            orbit_proto::role_settings::DEFAULT_VARNISH_ORIGIN_PORT,
        )?,
        varnish_memory_mb: None,
        varnish_ignore_cookies: None,
        nested_fleet: None,
        nested_fleet_source: None,
        nested_memory_cap_gib: None,
        max_concurrent_vms: None,
        remote_control: None,
        devices: None,
        devices_allow_agents: None,
        remote_control_terminal: None,
        task_priority: None,
        task_instances: None,
        task_slots: None,
        linux_architecture: None,
    };
    rs.validate()
        .map_err(|e| format!("invalid role settings in agent.env: {e}"))?;
    Ok(rs)
}

/// Seeds `<state>/role-settings.json` once from `ORBIT_*` values (process environment overlaid on
/// `agent_env_path`) when `role-settings.json` does not yet exist. If `role-settings.json`
/// already exists, leaves it untouched and returns `Ok(false)`.
pub fn seed_role_settings_if_missing(
    roles: &Settings,
    agent_env_path: &Path,
    process_env: impl Fn(&str) -> Option<String>,
) -> Result<bool, String> {
    let _lock = lock(roles)?;
    let path = roles.role_settings_path();
    match fs::symlink_metadata(&path) {
        Ok(_) => return Ok(false),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("stat {path}: {e}")),
    }
    let file_env = match fs::read_to_string(agent_env_path) {
        Ok(contents) => parse_env_file(&contents),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => std::collections::BTreeMap::new(),
        Err(e) => return Err(format!("read {}: {e}", agent_env_path.display())),
    };
    let rs = role_settings_from_env(|key| {
        process_env(key)
            .filter(|v| !v.is_empty())
            .or_else(|| file_env.get(key).cloned())
            .filter(|v| !v.is_empty())
    })?;
    roles.save_role_settings(&rs)?;
    Ok(true)
}

/// Params `{"role": ..., "settings"?: {...}, "pki"?: {...}, "runtimes"?: {"php": [...], "bun": [...]}, "nats"?: {...},
/// "bus"?: {...}, "mail_target"?: {"address", "port"}, "hub_public_key"?: base64url, "hub_url"?: origin}`.
/// Installs and starts what the role needs. The PKI replaces the node's as the settings do: a node the Hub sends
/// none serves no sites and keeps none. The runtime set replaces the node's when sent.
///
/// `bus` goes through its orbit-bus install ([`roles::bus::apply`]), which needs the Hub's config.
///
/// `dns` goes through its orbit-dns install ([`roles::dns::apply`]), never the step runner: with no `"dns"` pin (the
/// Hub's enrollment sends none) it starts nothing and the role is recorded; the Orbit Agent never serves port 53.
pub fn add(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    super::bulk::pin_hub_key(ctx, params)?;
    super::bulk::keep_hub_url(ctx, params)?;
    let role = role_param(params)?;
    add_with(ctx, params, |settings, sent| {
        super::firewall::sync(settings, sent, role)
    })
}

fn add_with(
    ctx: &Context,
    params: &Value,
    sync_firewall: impl FnOnce(&Settings, &super::firewall::Sent) -> Result<(), ActionError>,
) -> Result<Value, ActionError> {
    let role = role_param(params)?;
    let requested = parse_settings(params)?;
    let firewall = super::firewall::Sent::of(params)?;
    let pki = parse_pki(params)?;
    let runtimes = parse_runtimes(params)?;
    let conn_server = parse_conn_server(params)?;
    let broker = parse_broker(params)?;
    let bus = parse_bus(params)?;
    let mail = parse_mail_target(params)?;
    let provider_clis = parse_provider_clis(params)?;
    let _lock = lock(&ctx.roles)?;
    let order = super::firewall::RoleOrder::begin(&ctx.roles)?;
    adopt_name(&ctx.roles, role)?;
    let s = resolve_settings(&ctx.roles, requested)?
        .with_runtimes(runtimes)?
        .with_pki(pki)?
        .with_broker(broker)?
        .with_provider_clis(provider_clis)?
        .effective();
    let plan_settings = match &conn_server {
        Some(pin) => s.with_conn_server_pin(pin),
        None => s.clone(),
    };
    let dns_pin = match &params["dns"] {
        Value::Null => None,
        pin => Some(
            orbit_proto::server_binary::BinaryPin::deserialize(pin)
                .map_err(|e| format!("invalid dns: {e}"))?,
        ),
    };
    let plan = roles::install(role, &plan_settings);
    let steps = if role == "dns" {
        let (mut report, problems) = roles::dns::apply(&plan_settings, dns_pin.as_ref(), &plan)?;
        if let (Some(first), false) = (report.first_mut(), problems.is_empty()) {
            first["problems"] = json!(problems);
        }
        report
    } else if role == orbit_proto::BUS_ROLE {
        roles::bus::apply(&plan_settings, bus.as_ref(), &plan)?
    } else {
        let mut run = roles::Run::default();
        let report = apply(&plan_settings, role, &plan, &mut run)?;
        // A CLI that did not install is reported by the node, never as done; the role's other steps stand.
        if run.provider_failure.is_some() {
            orbit_agent::provider_cli::record_outcome(
                std::path::Path::new(&s.state),
                Some(orbit_proto::provider_cli::INSTALL_FAILED),
            )?;
        } else if s.provider_clis.is_some() && matches!(role, "app-dev" | "app-prod") {
            orbit_agent::provider_cli::record_outcome(std::path::Path::new(&s.state), None)?;
        }
        report
    };
    if role == "app-dev"
        && let Some(pin) = &conn_server
    {
        s.save_conn_server(&pin.identity)?;
    }
    // A node that still runs its own Mailpit switches only with a converge, which also withdraws that one's Route.
    let mail = match mail {
        Some(target) if role == "app-dev" && roles::mailpit::Files::of(&s).own().is_none() => Some(
            super::instance::mail_target::switch(ctx, &s, target, false)?,
        ),
        _ => None,
    };
    sync_firewall(&s, &firewall)?;
    if matches!(role, "app-dev" | "app-prod") {
        super::providers::Host::live(&s).reclaim_parts(&plan_settings, &s.reload_conn_server());
    }
    let mut out = report(role, "installed", steps);
    if let Some(mail) = mail {
        out["mail"] = mail;
    }
    order.done();
    Ok(out)
}

/// Runs a role's install `steps` within `run` and records their digest in the role mark. An
/// existing mark is emptied first, so a failed or interrupted run leaves the role installed but
/// with no record, and the next converge runs it again. Paths changed earlier in `run` (by another
/// role of the same converge) restart this role's services too. The caller holds the role lock.
pub fn apply(
    s: &Settings,
    role: &str,
    steps: &[Step],
    run: &mut roles::Run,
) -> Result<Vec<Value>, ActionError> {
    if role == "dns" {
        // Its steps would start `<prefix>-dns.service` before a zone is saved and without verifying its answers.
        return Err(ActionError::from(
            "dns.handover_required: the dns role is applied by its orbit-dns install, not the step runner".to_owned(),
        ));
    }
    if role == orbit_proto::BUS_ROLE {
        // Its steps would start `<prefix>-bus.service` without a build and a config.
        return Err(ActionError::from(
            "bus.install_required: the bus role is applied by its orbit-bus install, not the step runner".to_owned(),
        ));
    }
    let marks = s.role_marks();
    let mark = format!("{marks}/{role}");
    if Path::new(&mark).exists() {
        write_mark(&mark, "")?;
    }
    let report = run.steps(steps)?;
    fs::create_dir_all(&marks).map_err(|e| format!("create {marks}: {e}"))?;
    write_mark(&mark, &check::plan_digest(steps))?;
    Ok(report)
}

/// Moves the record of the Hub's role to `role`, the name the Hub's order uses, when the node holds it under the other
/// one ([`orbit_proto::other_hub_role_name`]). The record keeps its digest: both names install the same steps, so a
/// rename in either direction runs none, uninstalls nothing and restarts nothing. Any other role is left alone. The
/// caller holds the role lock.
pub(crate) fn adopt_name(s: &Settings, role: &str) -> Result<(), String> {
    let Some(former) = orbit_proto::other_hub_role_name(role) else {
        return Ok(());
    };
    let marks = s.role_marks();
    let (from, to) = (format!("{marks}/{former}"), format!("{marks}/{role}"));
    let moved = if Path::new(&to).exists() {
        fs::remove_file(&from)
    } else {
        fs::rename(&from, &to)
    };
    match moved {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(format!("rename role {former} to {role}: {e}"))
        }
        _ => Ok(()),
    }
}

/// The plan digest of the role's last successful apply, if its mark holds one.
pub fn applied(s: &Settings, role: &str) -> Option<String> {
    read_mark(s, role).filter(|mark| !mark.is_empty() && mark != REMOVING)
}

fn read_mark(s: &Settings, role: &str) -> Option<String> {
    let mark = fs::read_to_string(format!("{}/{role}", s.role_marks())).ok()?;
    Some(mark.trim().to_owned())
}

/// Whether a websocket teardown reached the point where it can change the host.
pub(crate) fn websocket_removal_started(s: &Settings) -> bool {
    read_mark(s, "websocket").as_deref() == Some(REMOVING)
}

/// Records `digest` as the plan digest of `role`'s last successful apply. The caller holds the role lock.
pub(crate) fn record_applied(s: &Settings, role: &str, digest: &str) -> Result<(), String> {
    let marks = s.role_marks();
    fs::create_dir_all(&marks).map_err(|e| format!("create {marks}: {e}"))?;
    write_mark(&format!("{marks}/{role}"), digest)
}

/// Writes a mark through a new file and a rename; only root reads it.
fn write_mark(mark: &str, digest: &str) -> Result<(), String> {
    let tmp = format!("{mark}.new");
    let written = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .and_then(|mut f| f.write_all(digest.as_bytes()))
        .and_then(|()| fs::rename(&tmp, mark));
    written.map_err(|e| format!("record {mark}: {e}"))
}

/// Params `{"role": ..., "purge": bool}`. Stops and removes what the role installed. Data a
/// role keeps (the PostgreSQL volume and password) goes only with `purge: true`.
///
/// The Hub's role goes under whichever name the node recorded it ([`adopt_name`]): a rename the Hub did not see finish
/// leaves the node the other name, and the Hub never sends this order for a rename.
pub fn remove(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let role = role_param(params)?;
    let firewall = super::firewall::Sent::of(params)?;
    let purge = match &params["purge"] {
        Value::Null => false,
        Value::Bool(b) => *b,
        _ => return Err("params.purge must be a boolean".into()),
    };
    let _lock = lock(&ctx.roles)?;
    let order = super::firewall::RoleOrder::begin(&ctx.roles)?;
    adopt_name(&ctx.roles, role)?;
    let s = &ctx.roles.effective();
    let remaining = installed_roles(&s.role_marks())
        .into_iter()
        .filter(|r| r != role)
        .collect::<Vec<_>>();
    let mark = format!("{}/{role}", s.role_marks());
    if role == "websocket" {
        prepare_websocket_removal(&ctx.websocket_enabled, || {
            roles::websocket::check_removable(s)?;
            fs::create_dir_all(s.role_marks()).map_err(|e| format!("create role records: {e}"))?;
            write_mark(&mark, REMOVING)
        })?;
    }
    let steps = if role == "dns" {
        // The service stops and its process exits before the zone file goes: `orbit-dns` keeps serving its last zone
        // when only the file is deleted.
        let retired = roles::dns::retire(
            &mut roles::dns::SystemService::new(s),
            &orbit_agent_vpn::dns::ZoneFile::new(&s.state),
            || roles::run(&roles::uninstall(role, &remaining, purge, s)),
        )?;
        vec![retired]
    } else {
        roles::run(&roles::uninstall(role, &remaining, purge, s))?
    };
    match fs::remove_file(&mark) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("forget role {role}: {e}").into()),
    }
    if role == "app-dev" {
        roles::ai_forwarder::disable(ctx)?;
        roles::mailpit::Files::of(s).forget()?;
    }
    let vpn = if role == "vpn" {
        Some(super::vpn::role_removed(ctx, purge)?)
    } else {
        None
    };
    super::firewall::sync(s, &firewall, role)?;
    let mut out = report(role, "removed", steps);
    if let Some(vpn) = vpn {
        out["vpn"] = vpn;
    }
    out["purged"] = json!(purge);
    out["kept_for"] = json!(remaining);
    order.done();
    Ok(out)
}

fn prepare_websocket_removal(
    enabled: &tokio::sync::watch::Sender<bool>,
    check: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    let was_enabled = enabled.send_replace(false);
    if let Err(err) = check() {
        enabled.send_replace(was_enabled);
        return Err(format!("websocket.removal_refused: {err}"));
    }
    Ok(())
}

/// Takes the node's role lock; it holds until the returned guard drops.
pub fn lock(s: &roles::Settings) -> Result<orbit_host::FileLock, String> {
    fs::create_dir_all(&s.state).map_err(|e| format!("create {}: {e}", s.state))?;
    let path = format!("{}/roles.lock", s.state);
    orbit_host::lock_exclusive(&orbit_host::NodeSystem::new(), &path, orbit_host::LOCK_WAIT)
        .map_err(|f| format!("{}: {}", f.code, f.detail))
}

/// The node's role lock when no order holds it.
pub fn try_lock(s: &roles::Settings) -> Result<Option<orbit_host::FileLock>, String> {
    let path = format!("{}/roles.lock", s.state);
    let wait = std::time::Duration::ZERO;
    match orbit_host::lock_exclusive(&orbit_host::NodeSystem::new(), &path, wait) {
        Ok(lock) => Ok(Some(lock)),
        Err(failure) if failure.code == "host.lock_busy" => Ok(None),
        Err(failure) => Err(format!("{}: {}", failure.code, failure.detail)),
    }
}

fn report(role: &str, done: &str, steps: Vec<Value>) -> Value {
    let changed = steps.iter().filter(|s| s["changed"] == true).count();
    json!({"role": role, done: true, "changed": changed, "steps": steps})
}

/// The roles recorded under `dir`. A missing folder means none.
pub fn installed_roles(dir: &str) -> Vec<String> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut roles: Vec<String> = entries
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|r| is_role(r))
        .collect();
    roles.sort();
    roles
}

fn role_param(params: &Value) -> Result<&str, String> {
    let role = params["role"].as_str().ok_or("params.role is required")?;
    if !is_role(role) {
        return Err(format!("unknown role: {role}"));
    }
    Ok(role)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn websocket_removal_pauses_before_teardown_and_restores_only_on_refusal() {
        let enabled = tokio::sync::watch::Sender::new(true);
        let refusal = prepare_websocket_removal(&enabled, || {
            assert!(!*enabled.borrow(), "the registry must stop before removal");
            Err("container ownership could not be verified".into())
        })
        .unwrap_err();
        assert!(refusal.starts_with("websocket.removal_refused:"));
        assert!(
            *enabled.borrow(),
            "the untouched role must keep its watcher"
        );

        prepare_websocket_removal(&enabled, || {
            assert!(!*enabled.borrow(), "the registry must stop before removal");
            Ok(())
        })
        .unwrap();
        assert!(
            !*enabled.borrow(),
            "teardown or partial failure must keep the watcher disabled"
        );
    }

    #[test]
    fn installed_roles_reads_only_known_roles() {
        let dir = std::env::temp_dir().join(format!("orbit-role-marks-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        for name in ["websocket", "app-dev", "stray"] {
            fs::write(dir.join(name), b"").unwrap();
        }
        assert_eq!(
            installed_roles(dir.to_str().unwrap()),
            ["app-dev", "websocket"]
        );
        fs::remove_dir_all(&dir).unwrap();
        assert!(installed_roles(dir.to_str().unwrap()).is_empty());
    }

    #[test]
    fn a_role_action_waits_for_the_one_holding_the_lock() {
        let mut settings = crate::executor::roles::tests::settings("orbit");
        settings.state = std::env::temp_dir()
            .join(format!("orbit-role-lock-{}", std::process::id()))
            .to_string_lossy()
            .into_owned();
        let held = lock(&settings).expect("the first lock");
        let path = format!("{}/roles.lock", settings.state);
        let second = orbit_host::lock_exclusive(
            &orbit_host::NodeSystem::new(),
            &path,
            std::time::Duration::from_millis(300),
        );
        assert_eq!(second.map(drop).map_err(|f| f.code), Err("host.lock_busy"));
        drop(held);
        assert!(lock(&settings).is_ok());
        fs::remove_dir_all(&settings.state).unwrap();
    }

    /// `role.add dns` from a fresh hub enrollment, which carries no `orbit-dns` pin, with a zone saved: nothing starts,
    /// the zone file stays as it was, and the Orbit Agent binds nothing on the zone's address.
    #[test]
    fn role_add_dns_without_a_pin_starts_no_unit_and_binds_nothing() {
        let ctx = crate::executor::tests::ctx();
        let zone: orbit_agent_vpn::dns::Published = serde_json::from_value(json!({
            "listen": "127.0.0.1",
            "zone": {"records": {"hub.orbit": "10.6.0.2"}}
        }))
        .unwrap();
        let file = orbit_agent_vpn::dns::ZoneFile::new(&ctx.roles.state);
        file.apply(zone.clone()).unwrap();
        let saved = fs::read(file.path()).unwrap();

        let mut synced = false;
        let out = add_with(&ctx, &json!({"role": "dns"}), |_, _| {
            synced = true;
            Ok(())
        })
        .unwrap();
        assert!(synced);
        assert_eq!(out["installed"], true, "{out}");
        assert_eq!(out["changed"], 0, "{out}");
        let text = out.to_string();
        assert!(
            text.contains("no_pin") && text.contains("dns.pin_missing"),
            "{text}"
        );
        assert!(
            !text.contains("\"changed\":true"),
            "nothing was started: {text}"
        );

        // The zone file is untouched for the service; the role is recorded installed but deferred: no applied plan,
        // so it stays out of sync until a pin verifies it.
        assert_eq!(fs::read(file.path()).unwrap(), saved);
        assert_eq!(file.saved().unwrap(), Some(zone));
        let s = ctx.roles.effective();
        assert_eq!(applied(&s, "dns"), None);
        assert!(installed_roles(&s.role_marks()).contains(&"dns".to_owned()));
        // A bad pin is refused before anything changes.
        let err = add_with(
            &ctx,
            &json!({"role": "dns", "dns": {"commit": "x"}}),
            |_, _| Ok(()),
        )
        .unwrap_err();
        assert!(
            err.message().starts_with("invalid dns"),
            "{}",
            err.message()
        );
        assert_eq!(fs::read(file.path()).unwrap(), saved);
        let _ = fs::remove_dir_all(&ctx.roles.state);
    }

    #[test]
    fn the_step_runner_refuses_the_dns_role() {
        let mut s = roles::tests::settings("orbit");
        let dir = tempfile::tempdir().unwrap();
        s.state = dir.path().to_string_lossy().into_owned();
        let err = apply(
            &s,
            "dns",
            &roles::install("dns", &s),
            &mut roles::Run::default(),
        )
        .unwrap_err();
        assert!(
            err.message().starts_with("dns.handover_required"),
            "{}",
            err.message()
        );
        assert_eq!(applied(&s, "dns"), None);
        assert!(installed_roles(&s.role_marks()).is_empty());
    }

    #[test]
    fn apply_records_the_plan_digest_only_after_success() {
        let mut s = roles::tests::settings("orbit");
        s.state = std::env::temp_dir()
            .join(format!("orbit-role-apply-{}", std::process::id()))
            .to_str()
            .unwrap()
            .into();
        let id = |flag: &str| {
            let out = std::process::Command::new("id")
                .arg(flag)
                .output()
                .expect("id runs");
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        let (user, group) = (id("-un"), id("-gn"));
        let scratch = tempfile::tempdir().unwrap();
        let path = format!("{}/site.conf", scratch.path().display());
        // A file whose check passes is written; one whose check fails is not, and fails the step.
        let file = |content: &str, check: &str| Step::File {
            owned: roles::Owned::new(path.clone(), &user, &group, 0o644),
            content: content.into(),
            check: Some(vec![check.into()]),
        };
        let ok = [file("ok\n", "true")];
        apply(&s, "websocket", &ok, &mut roles::Run::default()).unwrap();
        assert_eq!(applied(&s, "websocket"), Some(check::plan_digest(&ok)));

        let failing = [file("bad\n", "false")];
        assert!(apply(&s, "websocket", &failing, &mut roles::Run::default()).is_err());
        assert_eq!(applied(&s, "websocket"), None);
        assert_eq!(fs::read_to_string(&path).unwrap(), "ok\n");
        assert_eq!(installed_roles(&s.role_marks()), ["websocket"]);
        fs::remove_dir_all(&s.state).unwrap();
    }

    #[test]
    fn resolve_settings_persists_role_settings_and_overlays_effective_settings() {
        let mut base = roles::tests::settings("orbit-alt");
        base.state = std::env::temp_dir()
            .join(format!("orbit-role-settings-{}", uuid::Uuid::new_v4()))
            .to_string_lossy()
            .into_owned();
        let rs = orbit_proto::RoleSettings {
            caddy_http_port: Some(8480),
            caddy_https_port: Some(8444),
            instance_project: Some("alt-instances".into()),
            instance_pool: Some("alt-instances".into()),
            zfs_parent_dataset: Some("fast".into()),
            zfs_arc_max: Some(4 * 1024 * 1024 * 1024),
            release_pool_size: None,
            ..Default::default()
        };
        let eff = resolve_settings(&base, Some(rs.clone())).unwrap();
        assert_eq!(eff.http_port, 8480);
        assert_eq!(eff.https_port, 8444);
        assert_eq!(
            roles::instances::project(&base, roles::runtime::Flavor::Development),
            "alt-instances"
        );
        assert_eq!(
            roles::instances::pool(&base, roles::runtime::Flavor::Development),
            "alt-instances"
        );
        // Reloading from disk via base.effective() sees the exact same values.
        let reloaded = base.effective();
        assert_eq!(reloaded.http_port, 8480);
        assert_eq!(reloaded.zfs_parent_dataset.as_deref(), Some("fast"));
        assert_eq!(reloaded.zfs_arc_max, Some(4 * 1024 * 1024 * 1024));
        assert_eq!(reloaded.role_settings_digest(), rs.digest());
        fs::remove_dir_all(&base.state).unwrap();
    }

    #[test]
    fn resolve_settings_clears_only_override_and_single_override_without_startup_fallback() {
        let mut base = roles::tests::settings("orbit-alt");
        base.state = std::env::temp_dir()
            .join(format!("orbit-role-clear-{}", uuid::Uuid::new_v4()))
            .to_string_lossy()
            .into_owned();
        // Simulate startup settings seeded from node:add before any clear.
        base.http_port = 8480;
        base.https_port = 8444;
        base.instance_project = Some("alt-instances".into());
        base.instance_pool = Some("alt-instances".into());
        base.zfs_parent_dataset = Some("fast".into());
        base.zfs_arc_max = Some(4 * 1024 * 1024 * 1024);

        let initial = orbit_proto::RoleSettings {
            caddy_http_port: Some(8480),
            caddy_https_port: Some(8444),
            instance_project: Some("alt-instances".into()),
            instance_pool: Some("alt-instances".into()),
            zfs_parent_dataset: Some("fast".into()),
            zfs_arc_max: Some(4 * 1024 * 1024 * 1024),
            release_pool_size: None,
            ..Default::default()
        };
        resolve_settings(&base, Some(initial)).unwrap();

        // Scenario (b): clearing one field (zfs_arc_max) while others remain must reset it to Orbit's
        // default, never fall back to the node:add startup value.
        let partial = orbit_proto::RoleSettings {
            caddy_http_port: Some(8480),
            caddy_https_port: Some(8444),
            instance_project: Some("alt-instances".into()),
            instance_pool: Some("alt-instances".into()),
            zfs_parent_dataset: Some("fast".into()),
            zfs_arc_max: None,
            release_pool_size: None,
            ..Default::default()
        };
        let eff = resolve_settings(&base, Some(partial.clone())).unwrap();
        assert_eq!(eff.http_port, 8480);
        assert_eq!(eff.zfs_arc_max, None);
        let reloaded = base.effective();
        assert_eq!(reloaded.http_port, 8480);
        assert_eq!(reloaded.zfs_arc_max, None);

        // Scenario (a): clearing the remaining overrides (empty RoleSettings) replaces
        // role-settings.json as a whole and resets every RoleSettings-owned field to its default.
        let empty = orbit_proto::RoleSettings::default();
        let eff = resolve_settings(&base, Some(empty.clone())).unwrap();
        assert_eq!(eff.http_port, 80);
        assert_eq!(eff.https_port, 443);
        assert_eq!(eff.instance_project, None);
        assert_eq!(eff.instance_pool, None);
        assert_eq!(eff.zfs_parent_dataset, None);
        assert_eq!(eff.zfs_arc_max, None);
        let reloaded = base.effective();
        assert_eq!(reloaded.http_port, 80);
        assert_eq!(reloaded.https_port, 443);
        assert_eq!(reloaded.instance_project, None);

        // Omitting settings (None) also replaces role-settings.json with defaults instead of
        // keeping the previous file.
        resolve_settings(
            &base,
            Some(orbit_proto::RoleSettings {
                caddy_http_port: Some(8480),
                ..Default::default()
            }),
        )
        .unwrap();
        assert_eq!(base.effective().http_port, 8480);
        let eff = resolve_settings(&base, None).unwrap();
        assert_eq!(eff.http_port, 80);
        assert_eq!(base.effective().http_port, 80);
        assert_eq!(
            base.effective().role_settings_digest(),
            orbit_proto::RoleSettings::default().digest()
        );

        fs::remove_dir_all(&base.state).unwrap();
    }

    /// The Hub passes the retired ports on for older agents: this one drops them, and still finds its own Mailpit.
    #[test]
    fn role_settings_persist_without_the_retired_mailpit_ports() {
        let dir = tempfile::tempdir().unwrap();
        let mut base = roles::tests::settings("orbit");
        base.state = dir.path().to_str().unwrap().into();
        // An agent from before the fleet Mailpit saved them.
        fs::write(
            base.role_settings_path(),
            r#"{"caddy_http_port":8480,"mailpit_smtp_port":1125,"mailpit_ui_port":8125}"#,
        )
        .unwrap();
        let sent = base.effective().role_settings.unwrap();
        assert_eq!(sent.mailpit_smtp_port, Some(1125));
        roles::mailpit::tests::own_mailpit(dir.path(), "10.253.0.1:1125");
        for _ in 0..2 {
            let effective = resolve_settings(&base, Some(sent.clone())).unwrap();
            assert_eq!(effective.role_settings_digest(), sent.digest());
            assert_eq!(
                fs::read_to_string(base.role_settings_path()).unwrap(),
                r#"{"caddy_http_port":8480}"#
            );
        }
        let own = roles::mailpit::Files::in_folder(dir.path()).own().unwrap();
        assert_eq!(own.port, 1125);
    }

    #[test]
    fn persisted_beast_role_settings_survive_agent_restart_and_converge() {
        let mut beast = roles::tests::settings("orbit-alt");
        beast.state = std::env::temp_dir()
            .join(format!("orbit-beast-settings-{}", uuid::Uuid::new_v4()))
            .to_string_lossy()
            .into_owned();
        let beast_rs = orbit_proto::RoleSettings {
            caddy_http_port: Some(8480),
            caddy_https_port: Some(8444),
            instance_project: Some("alt-instances".into()),
            instance_pool: Some("alt-instances".into()),
            zfs_parent_dataset: Some("fast".into()),
            zfs_arc_max: None,
            release_pool_size: None,
            ..Default::default()
        };
        beast.save_role_settings(&beast_rs).unwrap();

        // A freshly started agent builds Settings with Orbit defaults (no RoleSettings env vars)
        // and reads Beast's persisted role-settings.json through effective().
        let eff = beast.effective();
        assert_eq!(eff.http_port, 8480);
        assert_eq!(eff.https_port, 8444);
        assert_eq!(eff.instance_project.as_deref(), Some("alt-instances"));
        assert_eq!(eff.instance_pool.as_deref(), Some("alt-instances"));
        assert_eq!(eff.zfs_parent_dataset.as_deref(), Some("fast"));
        assert_eq!(eff.zfs_arc_max, None);
        assert_eq!(eff.role_settings_digest(), beast_rs.digest());

        // Converging with Hub's stored Beast settings keeps every value unchanged.
        let converged = resolve_settings(&beast, Some(beast_rs.clone())).unwrap();
        assert_eq!(converged.http_port, 8480);
        assert_eq!(converged.https_port, 8444);
        assert_eq!(converged.instance_project.as_deref(), Some("alt-instances"));
        assert_eq!(converged.instance_pool.as_deref(), Some("alt-instances"));
        assert_eq!(converged.zfs_parent_dataset.as_deref(), Some("fast"));

        fs::remove_dir_all(&beast.state).unwrap();
    }

    #[test]
    fn seed_role_settings_from_agent_env_once_preserves_custom_ports_across_restart() {
        let dir = std::env::temp_dir().join(format!("orbit-seed-env-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let mut base = roles::tests::settings("orbit-alt");
        base.state = dir.join("state").to_string_lossy().into_owned();
        let agent_env = dir.join("agent.env");
        fs::write(
            &agent_env,
            "ORBIT_NODE=sabre\nORBIT_HTTP_PORT=8480\nORBIT_HTTPS_PORT=8443\nORBIT_MAILPIT_SMTP_PORT=1125\n",
        )
        .unwrap();

        // First startup on a pre-7cefb86 node without role-settings.json seeds it from agent.env,
        // leaving out the retired Mailpit ports.
        assert!(seed_role_settings_if_missing(&base, &agent_env, |_| None).unwrap());
        let expected = orbit_proto::RoleSettings {
            caddy_http_port: Some(8480),
            caddy_https_port: Some(8443),
            ..Default::default()
        };
        let eff = base.effective();
        assert_eq!(eff.http_port, 8480);
        assert_eq!(eff.https_port, 8443);
        assert_eq!(eff.role_settings, Some(expected.clone()));
        assert_eq!(eff.role_settings_digest(), expected.digest());
        // Caddy's configuration from effective() keeps 8480/8443, never 80/443.
        let caddy = roles::caddy::base(&eff);
        assert_eq!((caddy.http_port, caddy.https_port), (8480, 8443));

        // Second startup sees role-settings.json already present and does nothing.
        assert!(!seed_role_settings_if_missing(&base, &agent_env, |_| None).unwrap());

        // Once Hub clears settings to '{}' on converge, a subsequent agent restart must NOT
        // re-seed 8480/8443 from the old agent.env.
        resolve_settings(&base, Some(orbit_proto::RoleSettings::default())).unwrap();
        assert_eq!(base.effective().http_port, 80);
        assert_eq!(base.effective().https_port, 443);
        assert!(
            !seed_role_settings_if_missing(&base, &agent_env, |k| match k {
                "ORBIT_HTTP_PORT" => Some("8480".into()),
                "ORBIT_HTTPS_PORT" => Some("8443".into()),
                _ => None,
            })
            .unwrap()
        );
        assert_eq!(base.effective().http_port, 80);
        assert_eq!(base.effective().https_port, 443);

        // When agent.env only has default ports (80/443), role-settings.json is seeded as '{}'.
        let mut plain = roles::tests::settings("orbit");
        plain.state = dir.join("plain-state").to_string_lossy().into_owned();
        let plain_env = dir.join("plain.env");
        fs::write(&plain_env, "ORBIT_HTTP_PORT=80\nORBIT_HTTPS_PORT=443\n").unwrap();
        assert!(seed_role_settings_if_missing(&plain, &plain_env, |_| None).unwrap());
        assert_eq!(
            plain.effective().role_settings,
            Some(orbit_proto::RoleSettings::default())
        );

        fs::remove_dir_all(&dir).unwrap();
    }
}
