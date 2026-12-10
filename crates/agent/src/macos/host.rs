//! macOS Homebrew & `brew services` observers, resource metrics, and maintenance executors.

use std::collections::{BTreeMap, HashSet};
use std::process::{Command, Output};

use chrono::Utc;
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
        && !name.contains("..")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'@' | b'.' | b'/'))
}

/// Positive numeric Mac App Store ID (e.g. `1091189122` for Bear); refuses `0` (TestFlight/dev).
pub fn valid_mas_id(id: &str) -> bool {
    (1..=20).contains(&id.len())
        && id.bytes().all(|b| b.is_ascii_digit())
        && id.bytes().any(|b| b != b'0')
}

/// Finds `program` in `BREW_PATH` and returns its full path when installed.
pub fn find_program(program: &str) -> Option<String> {
    BREW_PATH.split(':').find_map(|dir| {
        let candidate = std::path::Path::new(dir).join(program);
        candidate
            .is_file()
            .then(|| candidate.to_string_lossy().into_owned())
    })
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
    /// Manager package key when different from display `name` (e.g. numeric App Store ID for `mas`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package: Option<String>,
    pub current: String,
    pub latest: String,
    pub outdated: bool,
    pub needs_quit: bool,
}

impl ToolItem {
    pub fn package_key(&self) -> &str {
        self.package.as_deref().unwrap_or(&self.name)
    }

    pub fn manager(&self) -> &'static str {
        match self.kind.as_str() {
            "cask" => "brew-cask",
            "mas" => "mas",
            _ => "brew",
        }
    }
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

struct ByteUsage {
    used: u64,
    total: u64,
}

pub fn host_metrics_summary() -> HostMetricsSummary {
    HostMetricsSummary {
        cpu_pct: cpu_usage_pct().unwrap_or(0),
        mem_pct: mem_usage().map_or(0, |m| pct(m.used, m.total)),
        disk_pct: root_disk_usage().map_or(0, |d| pct(d.used, d.total)),
    }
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

fn root_disk_usage() -> Option<ByteUsage> {
    // On macOS APFS, user data lives on `/System/Volumes/Data` while `/` is the sealed OS snapshot.
    let target = if std::path::Path::new("/System/Volumes/Data").exists() {
        "/System/Volumes/Data"
    } else {
        "/"
    };
    let mut cmd = Command::new("df");
    cmd.args(["-k", target]);
    let out = run_output(cmd).ok()?;
    parse_df_k(&out)
}

fn parse_df_k(output: &str) -> Option<ByteUsage> {
    let line = output.lines().nth(1)?;
    let cols: Vec<&str> = line.split_whitespace().collect();
    if cols.len() < 5 {
        return None;
    }
    let total = cols[1].parse::<u64>().ok()?.saturating_mul(1024);
    let avail = cols[3].parse::<u64>().ok()?.saturating_mul(1024);
    let used = total.saturating_sub(avail);
    Some(ByteUsage { used, total })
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
    #[serde(default)]
    installed_on_request: Option<bool>,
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

pub fn scan_brew_tools(primary_user: Option<&str>) -> Result<Vec<ToolItem>, String> {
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

/// Scans Mac App Store apps via `mas` when installed; returns `Ok(None)` when `mas` is absent.
pub fn scan_mas_tools(primary_user: Option<&str>) -> Result<Option<Vec<ToolItem>>, String> {
    if find_program("mas").is_none() {
        return Ok(None);
    }
    let list_out = run_output(user_command(primary_user, "mas", &["list"]))?;
    let outdated_out =
        run_output(user_command(primary_user, "mas", &["outdated"])).unwrap_or_default();
    Ok(Some(parse_mas_tools(&list_out, &outdated_out)))
}

/// Scans Homebrew (`formula`, `cask`) and Mac App Store (`mas`) tools together.
pub fn scan_tools(primary_user: Option<&str>) -> Result<Vec<ToolItem>, String> {
    let mut items = scan_brew_tools(primary_user)?;
    match scan_mas_tools(primary_user) {
        Ok(Some(mas_items)) => items.extend(mas_items),
        Ok(None) => {}
        Err(err) => tracing::warn!(%err, "mas tool scan failed; keeping Homebrew inventory"),
    }
    items.sort_by(|a, b| {
        a.name
            .to_ascii_lowercase()
            .cmp(&b.name.to_ascii_lowercase())
            .then_with(|| a.name.cmp(&b.name))
    });
    Ok(items)
}

/// Parses `mas list` (`<id>  <name>  (<version>)`) and `mas outdated` (`<id>  <name>  (<cur> -> <new>)`).
pub fn parse_mas_tools(list_output: &str, outdated_output: &str) -> Vec<ToolItem> {
    let mut latest_by_id: BTreeMap<String, String> = BTreeMap::new();
    for line in outdated_output.lines() {
        let trimmed = line.trim();
        let Some((id, rest)) = trimmed.split_once(char::is_whitespace) else {
            continue;
        };
        if !valid_mas_id(id) {
            continue;
        }
        let Some((_, parens)) = rest.rsplit_once('(') else {
            continue;
        };
        let Some(inner) = parens.strip_suffix(')') else {
            continue;
        };
        if let Some((_, new_ver)) = inner.split_once("->") {
            let latest = new_ver.trim();
            if !latest.is_empty() {
                latest_by_id.insert(id.to_owned(), latest.to_owned());
            }
        }
    }

    let mut items = Vec::new();
    for line in list_output.lines() {
        let trimmed = line.trim();
        let Some((id, rest)) = trimmed.split_once(char::is_whitespace) else {
            continue;
        };
        if !valid_mas_id(id) {
            continue;
        }
        let Some((name_part, parens)) = rest.rsplit_once('(') else {
            continue;
        };
        let Some(version_part) = parens.strip_suffix(')') else {
            continue;
        };
        let name = name_part.trim();
        let current = version_part.trim();
        if name.is_empty() || current.is_empty() {
            continue;
        }
        let latest = latest_by_id
            .get(id)
            .cloned()
            .unwrap_or_else(|| current.to_owned());
        let outdated = latest_by_id.contains_key(id);
        items.push(ToolItem {
            name: name.to_owned(),
            kind: "mas".into(),
            package: Some(id.to_owned()),
            current: current.to_owned(),
            latest,
            outdated,
            needs_quit: outdated,
        });
    }
    items.sort_by(|a, b| {
        a.name
            .to_ascii_lowercase()
            .cmp(&b.name.to_ascii_lowercase())
    });
    items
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
        // Only expose user-requested formulae, skipping transitive library dependencies.
        let on_request = f
            .installed
            .iter()
            .any(|i| i.installed_on_request.unwrap_or(true));
        if !on_request {
            continue;
        }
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
            package: None,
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
            package: None,
            current,
            latest,
            outdated: is_out,
            needs_quit: is_out,
        });
    }
    items.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(items)
}

/// Converts scanned macOS tools into the Gateway's `NodeState.tools` map (`brew`, `brew-cask`, `mas`).
pub fn tools_for_node_state(items: &[ToolItem]) -> BTreeMap<String, BTreeMap<String, String>> {
    let mut out: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    for item in items {
        out.entry(item.manager().into())
            .or_default()
            .insert(item.package_key().to_owned(), item.current.clone());
    }
    out
}

/// Human-readable display names for packages whose key differs from their display name (e.g. `mas`).
pub fn tool_names_for_node_state(items: &[ToolItem]) -> BTreeMap<String, BTreeMap<String, String>> {
    let mut out: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    for item in items {
        let Some(pkg) = item.package.as_deref() else {
            continue;
        };
        if pkg == item.name {
            continue;
        }
        out.entry(item.manager().into())
            .or_default()
            .insert(pkg.to_owned(), item.name.clone());
    }
    out
}

/// Keeps only scanned tools that are explicitly adopted/managed in the Gateway.
pub fn filter_managed_tools(
    items: Vec<ToolItem>,
    managed: &[orbit_proto::managed::Tool],
) -> Vec<ToolItem> {
    let by_key: std::collections::HashMap<(&str, &str), &orbit_proto::managed::Tool> = managed
        .iter()
        .map(|t| ((t.manager.as_str(), t.package.as_str()), t))
        .collect();
    items
        .into_iter()
        .filter_map(|mut item| {
            let adopted = by_key.get(&(item.manager(), item.package_key()))?;
            if let Some(display) = adopted.display_name.as_deref().filter(|s| !s.is_empty())
                && item.name == item.package_key()
            {
                item.name = display.to_owned();
            }
            Some(item)
        })
        .collect()
}

/// Keeps only local services that correspond to a Gateway-managed Process on this node.
pub fn filter_managed_processes(
    items: Vec<ProcessItem>,
    managed: &[orbit_proto::managed::Process],
) -> Vec<ProcessItem> {
    let names: HashSet<&str> = managed.iter().map(|p| p.name.as_str()).collect();
    items
        .into_iter()
        .filter(|proc| names.contains(proc.name.as_str()) || names.contains(proc.label.as_str()))
        .collect()
}

/// Resolves local upgrade targets strictly against Gateway-adopted tools.
///
/// Empty `targets` selects only outdated tools from `scanned_managed`. Named targets accept
/// `<manager>:<package>` (`brew:`, `brew-cask:`, `mas:`) or a bare Homebrew package name, and
/// fail if any requested target is not adopted.
pub fn resolve_managed_upgrades(
    targets: &[String],
    scanned_managed: &[ToolItem],
    managed: &[orbit_proto::managed::Tool],
) -> Result<Vec<(String, String)>, String> {
    if targets.is_empty() {
        return Ok(scanned_managed
            .iter()
            .filter(|item| item.outdated)
            .map(|item| (item.manager().to_owned(), item.package_key().to_owned()))
            .collect());
    }

    let mut resolved: Vec<(String, String)> = Vec::with_capacity(targets.len());
    for raw in targets {
        let matched = if let Some((prefix, pkg)) = raw.split_once(':') {
            let manager = match prefix {
                "brew" | "formula" => "brew",
                "brew-cask" | "cask" => "brew-cask",
                "mas" => "mas",
                other => return Err(format!("unsupported macOS tool manager: {other}")),
            };
            managed
                .iter()
                .find(|t| t.manager == manager && t.package == pkg)
                .ok_or_else(|| format!("tool {raw} is not adopted; adopt it in Orbit first"))?
        } else {
            let mut matches = managed.iter().filter(|t| {
                matches!(t.manager.as_str(), "brew" | "brew-cask") && t.package == *raw
            });
            let first = matches
                .next()
                .ok_or_else(|| format!("tool {raw} is not adopted; adopt it in Orbit first"))?;
            if matches.next().is_some() {
                return Err(format!(
                    "ambiguous tool {raw}; specify brew:{raw} or brew-cask:{raw}"
                ));
            }
            first
        };
        let key = (matched.manager.clone(), matched.package.clone());
        if !resolved.contains(&key) {
            resolved.push(key);
        }
    }
    Ok(resolved)
}

/// Resolves a local process label strictly against Gateway-managed Processes.
pub fn resolve_managed_process<'a>(
    label: &str,
    managed: &'a [orbit_proto::managed::Process],
) -> Result<&'a orbit_proto::managed::Process, String> {
    let bare = label.strip_prefix("homebrew.mxcl.").unwrap_or(label);
    managed
        .iter()
        .find(|p| p.name == label || p.name == bare)
        .ok_or_else(|| format!("process {label} is not adopted by Orbit"))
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

pub fn installed_tool_version(
    primary_user: Option<&str>,
    manager: &str,
    package: &str,
) -> Option<String> {
    let items = match manager {
        "brew" | "brew-cask" => scan_brew_tools(primary_user).ok()?,
        "mas" => scan_mas_tools(primary_user).ok()??,
        _ => return None,
    };
    let expected_kind = match manager {
        "brew-cask" => "cask",
        "mas" => "mas",
        _ => "formula",
    };
    items
        .into_iter()
        .find(|item| item.kind == expected_kind && item.package_key() == package)
        .map(|item| item.current)
}

/// Upgrades resolved adopted `(manager, package)` pairs individually.
pub fn upgrade_managed_tools(
    primary_user: Option<&str>,
    targets: &[(String, String)],
) -> Result<String, String> {
    let mut outputs = Vec::with_capacity(targets.len());
    for (manager, package) in targets {
        outputs.push(upgrade_tool(primary_user, manager, package)?);
    }
    Ok(outputs.join("\n"))
}

pub fn upgrade_tool(
    primary_user: Option<&str>,
    manager: &str,
    package: &str,
) -> Result<String, String> {
    match manager {
        "brew" => {
            if !valid_brew_token(package) {
                return Err(format!("invalid package name: {package}"));
            }
            run_output(user_command(
                primary_user,
                "brew",
                &["upgrade", "--formula", package],
            ))
        }
        "brew-cask" => {
            if !valid_brew_token(package) {
                return Err(format!("invalid package name: {package}"));
            }
            run_output(user_command(
                primary_user,
                "brew",
                &["upgrade", "--cask", package],
            ))
        }
        "mas" => {
            if !valid_mas_id(package) {
                return Err(format!("invalid mas app id: {package}"));
            }
            run_output(user_command(primary_user, "mas", &["upgrade", package]))
        }
        other => Err(format!("unsupported macOS tool manager: {other}")),
    }
}

pub fn install_tool(
    primary_user: Option<&str>,
    manager: &str,
    package: &str,
) -> Result<String, String> {
    match manager {
        "brew" => {
            if !valid_brew_token(package) {
                return Err(format!("invalid package name: {package}"));
            }
            run_output(user_command(
                primary_user,
                "brew",
                &["install", "--formula", package],
            ))
        }
        "brew-cask" => {
            if !valid_brew_token(package) {
                return Err(format!("invalid package name: {package}"));
            }
            run_output(user_command(
                primary_user,
                "brew",
                &["install", "--cask", package],
            ))
        }
        "mas" => {
            if !valid_mas_id(package) {
                return Err(format!("invalid mas app id: {package}"));
            }
            run_output(user_command(primary_user, "mas", &["install", package]))
        }
        other => Err(format!("unsupported macOS tool manager: {other}")),
    }
}

pub fn remove_tool(
    primary_user: Option<&str>,
    manager: &str,
    package: &str,
) -> Result<String, String> {
    match manager {
        "brew" => {
            if !valid_brew_token(package) {
                return Err(format!("invalid package name: {package}"));
            }
            let out = run_output(user_command(
                primary_user,
                "brew",
                &["uninstall", "--formula", package],
            ))?;
            // Clean up any transitive library dependencies no longer needed by other formulae.
            let _ = run_output(user_command(primary_user, "brew", &["autoremove"]));
            Ok(out)
        }
        "brew-cask" => {
            if !valid_brew_token(package) {
                return Err(format!("invalid package name: {package}"));
            }
            run_output(user_command(
                primary_user,
                "brew",
                &["uninstall", "--cask", package],
            ))
        }
        "mas" => {
            if !valid_mas_id(package) {
                return Err(format!("invalid mas app id: {package}"));
            }
            // `mas uninstall` requires root when moving App Store bundles out of /Applications.
            let mut cmd = if is_root() {
                let mut c = Command::new("mas");
                c.env("PATH", BREW_PATH);
                c.args(["uninstall", package]);
                c
            } else {
                user_command(primary_user, "mas", &["uninstall", package])
            };
            let _ = &mut cmd;
            run_output(cmd)
        }
        other => Err(format!("unsupported macOS tool manager: {other}")),
    }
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

#[cfg(test)]
mod tests {
    use super::parse_df_k;

    #[test]
    fn parses_root_disk_usage() {
        let df = parse_df_k(
            "Filesystem 1024-blocks Used Available Capacity Mounted on\n/dev/disk3s5 1000 790 140 86% /System/Volumes/Data\n",
        )
        .unwrap();
        assert_eq!(df.total, 1000 * 1024);
        assert_eq!(df.used, 860 * 1024);
    }
}
