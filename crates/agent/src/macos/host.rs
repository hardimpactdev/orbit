//! macOS Homebrew & `brew services` observers, resource metrics, and maintenance executors.

use std::collections::{BTreeMap, HashSet};
use std::process::{Command, Output};

use chrono::Utc;
use orbit_proto::metrics::{ByteUsage, DiskUsage, Load, NodeMetrics, Pressure, Stall};
use serde::{Deserialize, Serialize};

/// Standard `PATH` including Apple Silicon and Intel Homebrew prefixes.
pub const BREW_PATH: &str =
    "/opt/homebrew/bin:/opt/homebrew/sbin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";

pub fn is_root() -> bool {
    // SAFETY: `geteuid` is always safe to call and has no preconditions.
    unsafe { libc::geteuid() == 0 }
}

/// Runs `program` as `primary_user` when running as root, or directly in non-root dev mode.
pub fn user_command(primary_user: Option<&str>, program: &str, args: &[&str]) -> Command {
    if is_root()
        && let Some(user) = primary_user.filter(|u| !u.is_empty())
    {
        let mut cmd = Command::new("sudo");
        cmd.args([
            "-H",
            "-u",
            user,
            "env",
            &format!("PATH={BREW_PATH}"),
            program,
        ]);
        cmd.args(args);
        return cmd;
    }
    let mut cmd = Command::new(program);
    cmd.env("PATH", BREW_PATH);
    cmd.args(args);
    cmd
}

pub fn run_output(mut cmd: Command) -> Result<String, String> {
    let out: Output = cmd.output().map_err(|e| format!("spawn failed: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        let code = out
            .status
            .code()
            .map_or_else(|| "signal".into(), |c| c.to_string());
        if stderr.is_empty() {
            Err(format!("exited with status {code}"))
        } else {
            Err(format!("exited with status {code}: {stderr}"))
        }
    }
}

pub fn valid_brew_token(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'@' | b'.' | b'/'))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostMetricsSummary {
    pub cpu_pct: u8,
    pub mem_pct: u8,
    pub disk_pct: u8,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolItem {
    pub name: String,
    pub kind: String,
    pub current: String,
    pub latest: String,
    pub outdated: bool,
    pub needs_quit: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessItem {
    pub label: String,
    pub name: String,
    pub scope: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
}

pub fn os_version() -> Option<String> {
    let mut cmd = Command::new("sw_vers");
    cmd.arg("-productVersion");
    run_output(cmd)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

pub fn host_metrics_summary() -> HostMetricsSummary {
    HostMetricsSummary {
        cpu_pct: cpu_usage_pct().unwrap_or(0),
        mem_pct: mem_usage().map_or(0, |m| pct(m.used, m.total)),
        disk_pct: root_disk_usage().map_or(0, |d| pct(d.space.used, d.space.total)),
    }
}

pub fn node_metrics() -> NodeMetrics {
    let memory = mem_usage().unwrap_or(ByteUsage { used: 0, total: 0 });
    let disks = root_disk_usage().into_iter().collect();
    let cpu = cpu_usage_pct().map(|p| f64::from(p) / 100.0);
    let load = load_averages().unwrap_or(Load {
        one: 0.0,
        five: 0.0,
        fifteen: 0.0,
    });
    NodeMetrics {
        observed_at: Utc::now(),
        cores: vec![cpu],
        memory,
        swap: ByteUsage { used: 0, total: 0 },
        load,
        uptime_seconds: system_uptime_secs().unwrap_or(0),
        pressure: Pressure {
            cpu: Stall { some_avg10: None },
            memory: Stall { some_avg10: None },
            io: Stall { some_avg10: None },
        },
        disks,
        storage_pools: Vec::new(),
        containers: Vec::new(),
    }
}

pub fn load_averages() -> Option<Load> {
    let mut cmd = Command::new("sysctl");
    cmd.args(["-n", "vm.loadavg"]);
    let raw = run_output(cmd).ok()?;
    parse_loadavg(&raw)
}

pub fn parse_loadavg(raw: &str) -> Option<Load> {
    let trimmed = raw.trim().trim_start_matches('{').trim_end_matches('}');
    let mut nums = trimmed
        .split_whitespace()
        .filter_map(|s| s.parse::<f64>().ok());
    Some(Load {
        one: nums.next()?,
        five: nums.next()?,
        fifteen: nums.next()?,
    })
}

pub fn system_uptime_secs() -> Option<u64> {
    let mut cmd = Command::new("sysctl");
    cmd.args(["-n", "kern.boottime"]);
    let raw = run_output(cmd).ok()?;
    let boot = parse_boottime(&raw)?;
    let now = Utc::now().timestamp();
    u64::try_from(now.saturating_sub(boot)).ok()
}

pub fn parse_boottime(raw: &str) -> Option<i64> {
    let (_, after) = raw.split_once("sec = ")?;
    let secs = after.split([',', ' ', '}']).next()?.trim();
    secs.parse().ok()
}

fn pct(used: u64, total: u64) -> u8 {
    if total == 0 {
        return 0;
    }
    (((used as f64 / total as f64) * 100.0).round() as u8).min(100)
}

fn root_disk_usage() -> Option<DiskUsage> {
    // On macOS APFS, user data lives on `/System/Volumes/Data` while `/` is the sealed OS snapshot.
    let target = if std::path::Path::new("/System/Volumes/Data").exists() {
        "/System/Volumes/Data"
    } else {
        "/"
    };
    let mut cmd = Command::new("df");
    cmd.args(["-k", target]);
    let out = run_output(cmd).ok()?;
    parse_df_k(&out, "/")
}

pub fn parse_df_k(output: &str, mount: &str) -> Option<DiskUsage> {
    let line = output.lines().nth(1)?;
    let cols: Vec<&str> = line.split_whitespace().collect();
    if cols.len() < 5 {
        return None;
    }
    let total = cols[1].parse::<u64>().ok()?.saturating_mul(1024);
    let avail = cols[3].parse::<u64>().ok()?.saturating_mul(1024);
    let used = total.saturating_sub(avail);
    Some(DiskUsage {
        mount: mount.into(),
        filesystem: cols[0].into(),
        space: ByteUsage { used, total },
    })
}

fn mem_usage() -> Option<ByteUsage> {
    let mut total_cmd = Command::new("sysctl");
    total_cmd.args(["-n", "hw.memsize"]);
    let total: u64 = run_output(total_cmd).ok()?.trim().parse().ok()?;
    if total == 0 {
        return None;
    }
    let vm = run_output(Command::new("vm_stat")).ok()?;
    let page_size: u64 = vm
        .lines()
        .next()
        .and_then(|l| l.split("page size of ").nth(1))
        .and_then(|s| s.split_whitespace().next())
        .and_then(|n| n.parse().ok())
        .unwrap_or(16384);
    let (mut active, mut wired, mut compressed) = (0u64, 0u64, 0u64);
    for line in vm.lines().skip(1) {
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        let pages: u64 = v.trim().trim_end_matches('.').parse().unwrap_or(0);
        match k.trim() {
            "Pages active" => active = pages,
            "Pages wired down" => wired = pages,
            "Pages occupied by compressor" => compressed = pages,
            _ => {}
        }
    }
    let used = (active + wired + compressed).saturating_mul(page_size);
    Some(ByteUsage { used, total })
}

fn cpu_usage_pct() -> Option<u8> {
    let mut cores_cmd = Command::new("sysctl");
    cores_cmd.args(["-n", "hw.ncpu"]);
    let cores: f64 = run_output(cores_cmd).ok()?.trim().parse().ok()?;
    if cores <= 0.0 {
        return None;
    }
    let mut ps_cmd = Command::new("ps");
    ps_cmd.args(["-A", "-o", "%cpu"]);
    let out = run_output(ps_cmd).ok()?;
    let sum: f64 = out
        .lines()
        .skip(1)
        .filter_map(|l| l.trim().parse::<f64>().ok())
        .sum();
    Some(((sum / cores).round() as u8).min(100))
}

#[derive(Deserialize)]
struct BrewInfoV2 {
    #[serde(default)]
    formulae: Vec<BrewFormulaInfo>,
    #[serde(default)]
    casks: Vec<BrewCaskInfo>,
}

#[derive(Deserialize)]
struct BrewFormulaInfo {
    name: String,
    #[serde(default)]
    installed: Vec<BrewInstalledVersion>,
    versions: BrewFormulaVersions,
}

#[derive(Deserialize)]
struct BrewInstalledVersion {
    version: String,
}

#[derive(Deserialize)]
struct BrewFormulaVersions {
    #[serde(default)]
    stable: Option<String>,
}

#[derive(Deserialize)]
struct BrewCaskInfo {
    token: String,
    #[serde(default)]
    installed: Option<String>,
    version: String,
}

#[derive(Deserialize)]
struct BrewOutdatedV2 {
    #[serde(default)]
    formulae: Vec<BrewOutdatedEntry>,
    #[serde(default)]
    casks: Vec<BrewOutdatedEntry>,
}

#[derive(Deserialize)]
struct BrewOutdatedEntry {
    name: String,
    current_version: String,
}

pub fn scan_tools(primary_user: Option<&str>) -> Result<Vec<ToolItem>, String> {
    let installed_json = run_output(user_command(
        primary_user,
        "brew",
        &["info", "--installed", "--json=v2"],
    ))?;
    let outdated_json = run_output(user_command(
        primary_user,
        "brew",
        &["outdated", "--json=v2"],
    ))?;
    parse_brew_tools(&installed_json, &outdated_json)
}

pub fn parse_brew_tools(
    installed_json: &str,
    outdated_json: &str,
) -> Result<Vec<ToolItem>, String> {
    let info: BrewInfoV2 =
        serde_json::from_str(installed_json).map_err(|e| format!("parse brew info: {e}"))?;
    let outdated: BrewOutdatedV2 =
        serde_json::from_str(outdated_json).map_err(|e| format!("parse brew outdated: {e}"))?;
    let out_f: HashSet<&str> = outdated.formulae.iter().map(|f| f.name.as_str()).collect();
    let out_c: HashSet<&str> = outdated.casks.iter().map(|c| c.name.as_str()).collect();

    let mut items = Vec::with_capacity(info.formulae.len() + info.casks.len());
    for f in info.formulae {
        let current = f
            .installed
            .last()
            .map(|i| i.version.clone())
            .unwrap_or_default();
        let latest = outdated
            .formulae
            .iter()
            .find(|o| o.name == f.name)
            .map(|o| o.current_version.clone())
            .or(f.versions.stable)
            .unwrap_or_else(|| current.clone());
        items.push(ToolItem {
            outdated: out_f.contains(f.name.as_str()),
            name: f.name,
            kind: "formula".into(),
            current,
            latest,
            needs_quit: false,
        });
    }
    for c in info.casks {
        let current = c.installed.unwrap_or_else(|| c.version.clone());
        let latest = outdated
            .casks
            .iter()
            .find(|o| o.name == c.token)
            .map(|o| o.current_version.clone())
            .unwrap_or(c.version);
        let is_out = out_c.contains(c.token.as_str());
        items.push(ToolItem {
            name: c.token,
            kind: "cask".into(),
            current,
            latest,
            outdated: is_out,
            needs_quit: is_out,
        });
    }
    items.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(items)
}

/// Converts scanned Homebrew tools into the Gateway's `NodeState.tools` map (`brew`, `brew-cask`).
pub fn tools_for_node_state(items: &[ToolItem]) -> BTreeMap<String, BTreeMap<String, String>> {
    let mut out: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    for item in items {
        let mgr = if item.kind == "cask" {
            "brew-cask"
        } else {
            "brew"
        };
        out.entry(mgr.into())
            .or_default()
            .insert(item.name.clone(), item.current.clone());
    }
    out
}

pub fn scan_processes(primary_user: Option<&str>) -> Result<Vec<ProcessItem>, String> {
    let out = run_output(user_command(primary_user, "brew", &["services", "list"]))?;
    Ok(parse_brew_services(&out))
}

pub fn parse_brew_services(output: &str) -> Vec<ProcessItem> {
    let mut procs = Vec::new();
    for line in output.lines().skip(1) {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 2 {
            continue;
        }
        let name = parts[0];
        let status = match parts[1] {
            "started" => "running",
            "error" => "error",
            _ => "stopped",
        };
        procs.push(ProcessItem {
            label: format!("homebrew.mxcl.{name}"),
            name: name.to_owned(),
            scope: "brew".into(),
            status: status.into(),
            pid: None,
        });
    }
    procs
}

pub fn upgrade_tools(primary_user: Option<&str>, names: &[String]) -> Result<String, String> {
    for name in names {
        if !valid_brew_token(name) {
            return Err(format!("invalid package name: {name}"));
        }
    }
    let mut args = vec!["upgrade"];
    args.extend(names.iter().map(String::as_str));
    run_output(user_command(primary_user, "brew", &args))
}

pub fn install_tool(
    primary_user: Option<&str>,
    manager: &str,
    package: &str,
) -> Result<String, String> {
    if !valid_brew_token(package) {
        return Err(format!("invalid package name: {package}"));
    }
    let args: Vec<&str> = match manager {
        "brew" => vec!["install", "--formula", package],
        "brew-cask" => vec!["install", "--cask", package],
        other => return Err(format!("unsupported macOS tool manager: {other}")),
    };
    run_output(user_command(primary_user, "brew", &args))
}

pub fn remove_tool(
    primary_user: Option<&str>,
    manager: &str,
    package: &str,
) -> Result<String, String> {
    if !valid_brew_token(package) {
        return Err(format!("invalid package name: {package}"));
    }
    let args: Vec<&str> = match manager {
        "brew" => vec!["uninstall", "--formula", package],
        "brew-cask" => vec!["uninstall", "--cask", package],
        other => return Err(format!("unsupported macOS tool manager: {other}")),
    };
    run_output(user_command(primary_user, "brew", &args))
}

pub fn control_process(
    primary_user: Option<&str>,
    label: &str,
    verb: &str,
) -> Result<String, String> {
    let name = label.strip_prefix("homebrew.mxcl.").unwrap_or(label);
    if !valid_brew_token(name) {
        return Err(format!("invalid service label: {label}"));
    }
    run_output(user_command(
        primary_user,
        "brew",
        &["services", verb, name],
    ))
}

/// Finds the IPv4 address of the interface that routes to `gateway.orbit` (e.g. `utun9` -> `10.44.0.6`).
pub fn orbit_ip() -> Option<String> {
    let route = Command::new("route")
        .args(["-n", "get", "gateway.orbit"])
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    let route_out = String::from_utf8_lossy(&route.stdout);
    let iface = route_out
        .lines()
        .find_map(|l| l.trim().strip_prefix("interface:"))
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let ifcfg = Command::new("ifconfig")
        .arg(iface)
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    let ifcfg_out = String::from_utf8_lossy(&ifcfg.stdout);
    ifcfg_out
        .lines()
        .find_map(|l| l.trim().strip_prefix("inet "))
        .and_then(|rest| rest.split_whitespace().next())
        .map(ToOwned::to_owned)
}

pub fn local_hostname() -> String {
    Command::new("scutil")
        .args(["--get", "LocalHostName"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "mac".into())
}
