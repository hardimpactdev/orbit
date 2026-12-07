//! In-place adoption of a production data node (`data.adopt_inspect`, `data.adopt`, `data.adopt_rollback`).
//!
//! - `data.adopt_inspect`: read-only inventory of live Docker containers (omitting `Config.Env`), systemd services
//!   and systemd timers.
//! - `data.adopt`: verifies live PostgreSQL and Valkey containers bind ONLY on private non-loopback IPv4 addresses
//!   (WireGuard and LAN), verifies every adopted database/user credential live via `sqlx` (PostgreSQL) and
//!   `orbit_host::valkey::Client` (Valkey) without restarting either server, verifies live Docker and systemd
//!   Processes without restarting them, and atomically hands off old systemd timers to Omega Schedules across tick
//!   boundaries.
//! - `data.adopt_rollback`: re-enables replaced old timers and removes Omega Schedule units with the same
//!   tick-boundary guard, leaving database servers and Processes untouched.

use std::net::{Ipv4Addr, SocketAddr};
use std::process::{Command, Stdio};
use std::time::Duration;

use orbit_docker::{AdoptedContainer, PublishedPort};
use orbit_host::valkey;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{Connection as _, Row as _};
use zeroize::Zeroize as _;

use super::Context;
use super::database::session;
use super::schedules::{
    host::{self, AdoptSchedule},
    spec::Desired,
};

const DOCKER_TIMEOUT: u64 = 30;
const VALKEY_TIMEOUT: Duration = Duration::from_secs(5);

// ---- pure validation helpers ----

/// Checks that every published port binding on an adopted database container uses a private, non-loopback IPv4
/// address (never `""`, `0.0.0.0`, `::`, loopback or public IP), and that `required_address:port` (and optional
/// `required_lan:port`) are actually published on TCP.
pub fn check_private_binds(
    container: &str,
    ports: &[PublishedPort],
    required_port: u16,
    required_address: Ipv4Addr,
    required_lan: Option<Ipv4Addr>,
) -> Result<(), String> {
    if ports.is_empty() {
        return Err(format!(
            "database.public_bind_refused: container {container} publishes no ports"
        ));
    }
    for p in ports {
        let ip = p.host_ip.parse::<Ipv4Addr>().ok();
        let ok = ip.is_some_and(|addr| addr.is_private() && !addr.is_loopback());
        if !ok {
            return Err(format!(
                "database.public_bind_refused: container {container} binds port {} on non-private address {:?}",
                p.host_port, p.host_ip
            ));
        }
    }
    let has = |addr: Ipv4Addr| {
        ports.iter().any(|p| {
            p.protocol == "tcp"
                && p.host_port == required_port
                && p.host_ip.parse::<Ipv4Addr>().ok() == Some(addr)
        })
    };
    if !has(required_address) {
        return Err(format!(
            "database.bind_missing: container {container} does not publish {required_address}:{required_port}/tcp"
        ));
    }
    if let Some(lan) = required_lan
        && !has(lan)
    {
        return Err(format!(
            "database.bind_missing: container {container} does not publish LAN address {lan}:{required_port}/tcp"
        ));
    }
    Ok(())
}

/// Parses key=value output from `systemctl show` into a JSON object for one unit.
pub fn parse_systemd_show(unit: &str, text: &str) -> Value {
    let mut map = serde_json::Map::new();
    map.insert("unit".into(), json!(unit));
    for line in text.lines() {
        if let Some((k, v)) = line.split_once('=') {
            match k {
                "LoadState" => {
                    map.insert("load_state".into(), json!(v.trim()));
                }
                "ActiveState" => {
                    map.insert("active_state".into(), json!(v.trim()));
                }
                "SubState" => {
                    map.insert("sub_state".into(), json!(v.trim()));
                }
                "UnitFileState" => {
                    map.insert("unit_file_state".into(), json!(v.trim()));
                }
                "MainPID" => {
                    let pid = v.trim().parse::<i64>().unwrap_or(0);
                    map.insert("pid".into(), json!(pid));
                }
                "ExecMainStartTimestamp" => {
                    map.insert("started_at".into(), json!(v.trim()));
                }
                "FragmentPath" => {
                    map.insert("fragment_path".into(), json!(v.trim()));
                }
                "TimersCalendar" => {
                    map.insert("timers_calendar".into(), json!(v.trim()));
                }
                "NextElapseUSecRealtime" => {
                    map.insert("next_elapse".into(), json!(v.trim()));
                }
                "Unit" => {
                    map.insert("triggers".into(), json!(v.trim()));
                }
                _ => {}
            }
        }
    }
    Value::Object(map)
}

fn systemctl_show(unit: &str, props: &str) -> Result<Value, String> {
    let out = Command::new("timeout")
        .args([
            "15",
            "systemctl",
            "show",
            &format!("--property={props}"),
            "--",
            unit,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .map_err(|e| format!("systemctl show {unit}: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "systemctl show {unit} exited with {:?}",
            out.status.code()
        ));
    }
    Ok(parse_systemd_show(
        unit,
        &String::from_utf8_lossy(&out.stdout),
    ))
}

fn list_units_by_pattern(kind: &str, pattern: &str) -> Vec<String> {
    let Ok(out) = Command::new("timeout")
        .args([
            "15",
            "systemctl",
            "list-unit-files",
            &format!("--type={kind}"),
            "--no-legend",
            "--no-pager",
            "--plain",
            "--",
            pattern,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    let mut names: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .map(str::to_owned)
        .collect();
    names.sort();
    names.dedup();
    names
}

// ---- data.adopt_inspect ----

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct InspectParams {
    #[serde(default)]
    containers: Vec<String>,
    #[serde(default)]
    units: Vec<String>,
    #[serde(default)]
    timers: Vec<String>,
}

/// Read-only live inventory of Docker containers (omitting env secrets), systemd services and systemd timers.
pub fn inspect(_ctx: &Context, params: &Value) -> Result<Value, String> {
    let p: InspectParams =
        serde_json::from_value(params.clone()).map_err(|e| format!("data.invalid: {e}"))?;

    let container_names = if p.containers.is_empty() {
        orbit_docker::container_list_all(None, DOCKER_TIMEOUT).unwrap_or_default()
    } else {
        p.containers
    };
    let mut containers = Vec::with_capacity(container_names.len());
    for name in &container_names {
        if let Ok(c) = orbit_docker::container_inspect_adopted(name, None, DOCKER_TIMEOUT) {
            let private_binds_only = !c.ports.is_empty()
                && c.ports.iter().all(|bp| {
                    bp.host_ip
                        .parse::<Ipv4Addr>()
                        .ok()
                        .is_some_and(|ip| ip.is_private() && !ip.is_loopback())
                });
            let mut v = serde_json::to_value(&c).map_err(|e| e.to_string())?;
            v["private_binds_only"] = json!(private_binds_only);
            containers.push(v);
        }
    }

    let unit_names = if p.units.is_empty() {
        list_units_by_pattern("service", "orbit-process-*.service")
    } else {
        p.units
    };
    let mut units = Vec::with_capacity(unit_names.len());
    for u in &unit_names {
        if let Ok(info) = systemctl_show(
            u,
            "LoadState,ActiveState,SubState,UnitFileState,MainPID,ExecMainStartTimestamp,FragmentPath",
        ) {
            units.push(info);
        }
    }

    let timer_names = if p.timers.is_empty() {
        list_units_by_pattern("timer", "orbit-schedule-*.timer")
    } else {
        p.timers
    };
    let mut timers = Vec::with_capacity(timer_names.len());
    for t in &timer_names {
        if let Ok(info) = systemctl_show(
            t,
            "LoadState,ActiveState,SubState,UnitFileState,TimersCalendar,NextElapseUSecRealtime,FragmentPath,Unit",
        ) {
            timers.push(info);
        }
    }

    Ok(json!({
        "containers": containers,
        "units": units,
        "timers": timers,
    }))
}

// ---- data.adopt ----

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AdoptParams {
    #[serde(default)]
    database_servers: Vec<AdoptServerParams>,
    #[serde(default)]
    processes: Vec<AdoptProcessParams>,
    #[serde(default)]
    schedules: Vec<AdoptScheduleParams>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AdoptServerParams {
    slug: String,
    driver: String,
    container: String,
    port: u16,
    address: String,
    #[serde(default)]
    lan_address: Option<String>,
    #[serde(default)]
    root_password: Option<String>,
    #[serde(default)]
    default_open: bool,
    #[serde(default)]
    databases: Vec<AdoptDatabaseParams>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AdoptDatabaseParams {
    slug: String,
    #[serde(default)]
    database: String,
    #[serde(default)]
    username: String,
    #[serde(default)]
    password: String,
    #[serde(default)]
    users: Vec<AdoptUserParams>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AdoptUserParams {
    username: String,
    password: String,
}

impl Drop for AdoptServerParams {
    fn drop(&mut self) {
        if let Some(pw) = &mut self.root_password {
            pw.zeroize();
        }
    }
}

impl Drop for AdoptDatabaseParams {
    fn drop(&mut self) {
        self.password.zeroize();
    }
}

impl Drop for AdoptUserParams {
    fn drop(&mut self) {
        self.password.zeroize();
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AdoptProcessParams {
    name: String,
    runtime: String,
    runtime_unit: String,
    desired_state: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AdoptScheduleParams {
    schedule_id: String,
    #[serde(rename = "name")]
    _name: String,
    calendar: String,
    command: String,
    timeout_seconds: u32,
    working_directory: String,
    #[serde(default)]
    user: Option<String>,
    desired: Desired,
    replace_timer: String,
}

impl Drop for AdoptScheduleParams {
    fn drop(&mut self) {
        self.command.zeroize();
    }
}

fn verify_postgres_server(s: &AdoptServerParams, addr: Ipv4Addr) -> Result<Option<String>, String> {
    let mut postmaster_start: Option<String> = None;
    for d in &s.databases {
        let start = verify_pg_login(addr, s.port, &d.database, &d.username, &d.password)?;
        if let Some(prev) = &postmaster_start {
            if *prev != start {
                return Err(format!(
                    "database.server_restarted: {} postmaster start time changed during verification",
                    s.slug
                ));
            }
        } else {
            postmaster_start = Some(start);
        }
        for u in &d.users {
            let ustart = verify_pg_login(addr, s.port, &d.database, &u.username, &u.password)?;
            if let Some(prev) = &postmaster_start
                && *prev != ustart
            {
                return Err(format!(
                    "database.server_restarted: {} postmaster start time changed during verification",
                    s.slug
                ));
            }
        }
    }
    Ok(postmaster_start)
}

fn verify_pg_login(
    addr: Ipv4Addr,
    port: u16,
    database: &str,
    username: &str,
    password: &str,
) -> Result<String, String> {
    let opts = session::options_on_port(port, addr, username, password, database, Some("10000"));
    session::block_on(async move {
        let mut conn = session::connect(&opts)
            .await
            .map_err(|_| format!("database.login_failed: login {username} to {database} failed"))?;
        let row = sqlx::query(
            "SELECT current_database()::text, current_user::text, pg_postmaster_start_time()::text",
        )
        .fetch_one(&mut conn)
        .await
        .map_err(|_| format!("database.login_failed: check query for {username} failed"))?;
        let db: String = row.try_get(0).map_err(|_| "database.login_failed")?;
        let user: String = row.try_get(1).map_err(|_| "database.login_failed")?;
        let started: String = row.try_get(2).map_err(|_| "database.login_failed")?;
        let _ = conn.close().await;
        if db != database || user != username {
            return Err(format!(
                "database.login_mismatch: expected {username}@{database}, got {user}@{db}"
            ));
        }
        Ok(started)
    })?
}

fn verify_valkey_server(s: &AdoptServerParams, addr: Ipv4Addr) -> Result<(), String> {
    let endpoint = SocketAddr::from((addr, s.port));
    if let Some(pw) = &s.root_password {
        let mut client = valkey::Client::connect_admin(endpoint, VALKEY_TIMEOUT, "default", pw)
            .map_err(|f| format!("{}: default login on {} failed", f.code, s.slug))?;
        if !matches!(
            client
                .command(&["PING"])
                .map_err(|f| format!("{}: PING on {} failed", f.code, s.slug))?,
            valkey::Resp::Pong
        ) {
            return Err(format!(
                "valkey.ping_failed: {} did not answer PONG",
                s.slug
            ));
        }
    } else if s.default_open {
        let requires_pw = valkey::probe_endpoint(endpoint, VALKEY_TIMEOUT)
            .map_err(|f| format!("{}: probe on {} failed", f.code, s.slug))?;
        if requires_pw {
            return Err(format!(
                "valkey.authentication_required: {} requires a default password",
                s.slug
            ));
        }
    }
    for d in &s.databases {
        let user = if d.username.is_empty() {
            "default"
        } else {
            d.username.as_str()
        };
        if user == "default" && d.password.is_empty() && s.default_open {
            continue;
        }
        valkey::Client::connect_user(endpoint, VALKEY_TIMEOUT, user, &d.password)
            .map_err(|f| format!("{}: login {user} for {} failed", f.code, d.slug))?;
    }
    Ok(())
}

fn verify_server(s: &AdoptServerParams) -> Result<Value, String> {
    let addr: Ipv4Addr = s
        .address
        .parse()
        .ok()
        .filter(Ipv4Addr::is_private)
        .ok_or_else(|| format!("database.network_unavailable: {} address invalid", s.slug))?;
    let lan: Option<Ipv4Addr> = match &s.lan_address {
        Some(raw) => Some(
            raw.parse()
                .ok()
                .filter(Ipv4Addr::is_private)
                .ok_or_else(|| {
                    format!(
                        "database.network_unavailable: {} lan_address invalid",
                        s.slug
                    )
                })?,
        ),
        None => None,
    };
    let before: AdoptedContainer =
        orbit_docker::container_inspect_adopted(&s.container, None, DOCKER_TIMEOUT)
            .map_err(|f| format!("{}: container {} not readable", f.code, s.container))?;
    if before.status != "running" {
        return Err(format!(
            "database.server_not_running: container {} is {}",
            s.container, before.status
        ));
    }
    check_private_binds(&s.container, &before.ports, s.port, addr, lan)?;

    let postmaster_start = match s.driver.as_str() {
        "pgsql" => verify_postgres_server(s, addr)?,
        "redis" => {
            verify_valkey_server(s, addr)?;
            None
        }
        other => return Err(format!("database.driver_unsupported: {other}")),
    };

    let after = orbit_docker::container_inspect_adopted(&s.container, None, DOCKER_TIMEOUT)
        .map_err(|f| format!("{}: container {} vanished", f.code, s.container))?;
    if after.pid != before.pid || after.started_at != before.started_at {
        return Err(format!(
            "database.server_restarted: container {} changed pid or start time during adoption",
            s.container
        ));
    }
    Ok(json!({
        "slug": s.slug,
        "driver": s.driver,
        "container": s.container,
        "pid": after.pid,
        "started_at": after.started_at,
        "postmaster_start_time": postmaster_start,
        "ports": after.ports,
    }))
}

fn verify_process(p: &AdoptProcessParams) -> Result<Value, String> {
    match p.runtime.as_str() {
        "docker" => {
            let info =
                orbit_docker::container_inspect_adopted(&p.runtime_unit, None, DOCKER_TIMEOUT)
                    .map_err(|f| {
                        format!(
                            "{}: docker process {} ({}) not readable",
                            f.code, p.name, p.runtime_unit
                        )
                    })?;
            if p.desired_state == "running" && info.status != "running" {
                return Err(format!(
                    "process.not_running: container {} is {}",
                    p.runtime_unit, info.status
                ));
            }
            Ok(json!({
                "name": p.name,
                "runtime": "docker",
                "runtime_unit": p.runtime_unit,
                "pid": info.pid,
                "started_at": info.started_at,
                "status": info.status,
            }))
        }
        "systemd" => {
            let info = systemctl_show(
                &p.runtime_unit,
                "LoadState,ActiveState,SubState,MainPID,ExecMainStartTimestamp,FragmentPath",
            )?;
            if info["load_state"].as_str() != Some("loaded") {
                return Err(format!(
                    "process.unit_missing: systemd unit {} is not loaded",
                    p.runtime_unit
                ));
            }
            let active = info["active_state"].as_str().unwrap_or_default();
            if p.desired_state == "running" && active != "active" {
                return Err(format!(
                    "process.not_running: systemd unit {} is {active}",
                    p.runtime_unit
                ));
            }
            Ok(json!({
                "name": p.name,
                "runtime": "systemd",
                "runtime_unit": p.runtime_unit,
                "pid": info["pid"],
                "started_at": info["started_at"],
                "status": active,
            }))
        }
        other => Err(format!("process.runtime_unsupported: {other}")),
    }
}

/// Verifies live database servers, credentials and Processes without restarting them, then hands off replaced timers.
pub fn adopt(ctx: &Context, params: &Value) -> Result<Value, String> {
    let p: AdoptParams =
        serde_json::from_value(params.clone()).map_err(|e| format!("data.invalid: {e}"))?;

    // Verify ALL database servers & Processes first (read-only) before mutating any timers!
    let mut servers_out = Vec::with_capacity(p.database_servers.len());
    for s in &p.database_servers {
        servers_out.push(verify_server(s)?);
    }
    let mut processes_out = Vec::with_capacity(p.processes.len());
    for proc in &p.processes {
        processes_out.push(verify_process(proc)?);
    }
    // Hand off each timer atomically.
    let mut schedules_out = Vec::with_capacity(p.schedules.len());
    for s in &p.schedules {
        let out = host::adopt_handoff(
            ctx,
            &AdoptSchedule {
                schedule_id: &s.schedule_id,
                working_directory: &s.working_directory,
                user: s.user.as_deref(),
                calendar: &s.calendar,
                command: &s.command,
                timeout_seconds: s.timeout_seconds,
                desired: s.desired,
                replace_timer: &s.replace_timer,
            },
        )?;
        schedules_out.push(out);
    }

    Ok(json!({
        "database_servers": servers_out,
        "processes": processes_out,
        "schedules": schedules_out,
    }))
}

// ---- data.adopt_rollback ----

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RollbackParams {
    #[serde(default)]
    schedules: Vec<RollbackScheduleParams>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RollbackScheduleParams {
    schedule_id: String,
    #[allow(dead_code)]
    name: String,
    replace_timer: String,
    enable_old: bool,
}

/// Re-enables replaced old timers and removes Omega Schedule units without touching database servers or Processes.
pub fn rollback(ctx: &Context, params: &Value) -> Result<Value, String> {
    let p: RollbackParams =
        serde_json::from_value(params.clone()).map_err(|e| format!("data.invalid: {e}"))?;
    let mut restored = Vec::with_capacity(p.schedules.len());
    for s in &p.schedules {
        restored.push(host::adopt_rollback(
            ctx,
            &s.schedule_id,
            &s.replace_timer,
            s.enable_old,
        )?);
    }
    Ok(json!({"restored": restored}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn port(ip: &str, host: u16, container: u16) -> PublishedPort {
        PublishedPort {
            host_ip: ip.into(),
            host_port: host,
            container_port: container,
            protocol: "tcp".into(),
        }
    }

    #[test]
    fn check_private_binds_allows_wg_and_lan_and_refuses_wildcard_or_public() {
        let wg: Ipv4Addr = "10.44.0.3".parse().unwrap();
        let lan: Ipv4Addr = "10.0.0.6".parse().unwrap();

        assert!(
            check_private_binds(
                "services-postgres",
                &[port("10.44.0.3", 5434, 5432), port("10.0.0.6", 5434, 5432)],
                5434,
                wg,
                Some(lan),
            )
            .is_ok()
        );

        let err = check_private_binds(
            "services-postgres",
            &[port("0.0.0.0", 5434, 5432)],
            5434,
            wg,
            None,
        )
        .unwrap_err();
        assert!(err.starts_with("database.public_bind_refused"), "{err}");

        let err = check_private_binds("services-postgres", &[port("", 5434, 5432)], 5434, wg, None)
            .unwrap_err();
        assert!(err.starts_with("database.public_bind_refused"), "{err}");

        let err = check_private_binds(
            "services-postgres",
            &[port("85.9.217.155", 5434, 5432)],
            5434,
            wg,
            None,
        )
        .unwrap_err();
        assert!(err.starts_with("database.public_bind_refused"), "{err}");

        let err = check_private_binds(
            "services-postgres",
            &[port("10.44.0.3", 5434, 5432)],
            5434,
            wg,
            Some(lan),
        )
        .unwrap_err();
        assert!(err.starts_with("database.bind_missing"), "{err}");
    }

    #[test]
    fn parses_systemd_show_properties() {
        let text = "LoadState=loaded\nActiveState=active\nSubState=running\nMainPID=12345\nExecMainStartTimestamp=Mon 2026-12-07 10:00:00 UTC\nFragmentPath=/etc/systemd/system/import.service\n";
        let v = parse_systemd_show("import.service", text);
        assert_eq!(v["unit"], "import.service");
        assert_eq!(v["load_state"], "loaded");
        assert_eq!(v["active_state"], "active");
        assert_eq!(v["pid"], 12345);
        assert_eq!(v["fragment_path"], "/etc/systemd/system/import.service");
    }
}
