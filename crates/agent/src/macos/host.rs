//! macOS Homebrew & `brew services` observers, resource metrics, and maintenance executors.

use std::collections::{BTreeMap, HashSet};
use std::ffi::{CStr, CString};
use std::mem::MaybeUninit;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;
use std::process::{Command, Output};
use std::ptr;

use chrono::Utc;
use serde::{Deserialize, Serialize};

/// Standard `PATH` including Apple Silicon and Intel Homebrew prefixes.
pub const BREW_PATH: &str =
    "/opt/homebrew/bin:/opt/homebrew/sbin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";

pub fn effective_uid() -> u32 {
    // SAFETY: `geteuid` is always safe to call and has no preconditions.
    unsafe { libc::geteuid() }
}

pub fn is_root() -> bool {
    effective_uid() == 0
}

/// The uid of the user at the console: macOS gives `/dev/console` to the user of the active login session, and to
/// root at the login window.
pub fn console_uid() -> Option<u32> {
    std::fs::metadata("/dev/console").ok().map(|m| m.uid())
}

pub struct UnprivilegedUser {
    pub name: String,
    pub uid: u32,
    pub gid: u32,
    home: String,
}

pub fn resolve_unprivileged_user(name: &str) -> Result<UnprivilegedUser, String> {
    if name.is_empty()
        || name.starts_with('-')
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        return Err("invalid primary_user name".into());
    }
    let login = CString::new(name).map_err(|_| "invalid primary_user name")?;
    let mut buffer = vec![0; 4096];
    loop {
        let mut record = MaybeUninit::<libc::passwd>::uninit();
        let mut found = ptr::null_mut();
        // SAFETY: all pointers are valid for the call and buffer has the given length.
        let status = unsafe {
            libc::getpwnam_r(
                login.as_ptr(),
                record.as_mut_ptr(),
                buffer.as_mut_ptr(),
                buffer.len(),
                &raw mut found,
            )
        };
        if status == libc::ERANGE {
            buffer.resize(buffer.len() * 2, 0);
            continue;
        }
        if status != 0 || found.is_null() {
            return Err(format!("cannot resolve primary_user {name}"));
        }
        // SAFETY: getpwnam_r initialized record and its strings live in buffer.
        let record = unsafe { record.assume_init() };
        if record.pw_uid == 0 {
            return Err("primary_user must be an unprivileged account".into());
        }
        if record.pw_dir.is_null() {
            return Err("primary_user has no home directory".into());
        }
        // SAFETY: pw_dir is a non-null NUL-terminated string in the live buffer.
        let home = unsafe { CStr::from_ptr(record.pw_dir) }
            .to_str()
            .map_err(|_| "invalid home directory")?;
        if !Path::new(home).is_absolute() || home.contains(':') {
            return Err("invalid primary_user home directory".into());
        }
        return Ok(UnprivilegedUser {
            name: name.into(),
            uid: record.pw_uid,
            gid: record.pw_gid,
            home: home.into(),
        });
    }
}

pub fn primary_account(primary_user: Option<&str>) -> Result<UnprivilegedUser, String> {
    resolve_unprivileged_user(primary_user.ok_or("root daemon requires primary_user")?)
}

fn user_path(home: Option<&str>) -> String {
    match home {
        Some(h) => format!(
            "{h}/.vite-plus/bin:{h}/.local/bin:{h}/.cargo/bin:{h}/.bun/bin:{h}/Library/pnpm:{BREW_PATH}"
        ),
        None => BREW_PATH.to_owned(),
    }
}

/// Runs `program` as `primary_user` when running as root, or directly in non-root dev mode.
pub fn user_command(
    primary_user: Option<&str>,
    program: &str,
    args: &[&str],
) -> Result<Command, String> {
    command_for_identity(is_root(), primary_user, program, args)
}

fn command_for_identity(
    root: bool,
    primary_user: Option<&str>,
    program: &str,
    args: &[&str],
) -> Result<Command, String> {
    let mut cmd = if root {
        let account = primary_account(primary_user)?;
        let path = user_path(Some(&account.home));
        let mut cmd = Command::new("/usr/bin/sudo");
        cmd.args([
            "-n",
            "-H",
            "-u",
            &format!("#{}", account.uid),
            "--",
            "/usr/bin/env",
            &format!("PATH={path}"),
            program,
        ]);
        cmd
    } else {
        let mut cmd = Command::new(program);
        cmd.env(
            "PATH",
            user_path(
                std::env::var("HOME")
                    .ok()
                    .as_deref()
                    .filter(|h| !h.is_empty()),
            ),
        );
        cmd
    };
    cmd.args(args);
    Ok(cmd)
}

/// Runs `cmd` and returns stdout even when the command exits non-zero (e.g. `outdated` checks).
fn run_stdout_lossy(mut cmd: Command) -> String {
    cmd.output()
        .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
        .unwrap_or_default()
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

/// Composer global package name (`vendor/package`).
pub fn valid_composer_package(pkg: &str) -> bool {
    let Some((vendor, name)) = pkg.split_once('/') else {
        return false;
    };
    let segment_ok = |s: &str| {
        !s.is_empty()
            && !s.contains("..")
            && s.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
            && s.bytes().all(|b| {
                b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'.')
            })
    };
    pkg.len() <= 128 && !name.contains('/') && segment_ok(vendor) && segment_ok(name)
}

/// Global npm-ecosystem package name (`pkg` or `@scope/pkg`) for `bun`, `vp`, `pnpm`, and `npm`.
pub fn valid_npm_package(pkg: &str) -> bool {
    if pkg.is_empty() || pkg.len() > 128 || pkg.contains("..") {
        return false;
    }
    let segment_ok = |s: &str| {
        !s.is_empty()
            && s.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
            && s.bytes().all(|b| {
                b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'.')
            })
    };
    if let Some(rest) = pkg.strip_prefix('@') {
        let Some((scope, name)) = rest.split_once('/') else {
            return false;
        };
        !name.contains('/') && segment_ok(scope) && segment_ok(name)
    } else {
        !pkg.contains('/') && segment_ok(pkg)
    }
}

/// Alias for npm-registry package name validation used by `bun`.
pub fn valid_bun_package(pkg: &str) -> bool {
    valid_npm_package(pkg)
}

/// PyPI / PEP 508 package name for `uv tool`.
pub fn valid_uv_package(pkg: &str) -> bool {
    (1..=128).contains(&pkg.len())
        && !pkg.contains("..")
        && pkg.starts_with(|c: char| c.is_ascii_alphanumeric())
        && pkg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// Crates.io package name for `cargo install`.
pub fn valid_cargo_package(pkg: &str) -> bool {
    (1..=64).contains(&pkg.len())
        && pkg.starts_with(|c: char| c.is_ascii_alphabetic())
        && pkg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

/// Finds `program` in the user's package manager `PATH` and returns its full path.
pub fn find_program_for_user(primary_user: Option<&str>, program: &str) -> Option<String> {
    let home = if is_root() {
        Some(primary_account(primary_user).ok()?.home)
    } else {
        std::env::var("HOME").ok()
    };
    user_path(home.as_deref().filter(|h| !h.is_empty()))
        .split(':')
        .find_map(|dir| {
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
            "composer" => "composer",
            "bun" => "bun",
            "vp" => "vp",
            "uv" => "uv",
            "cargo" => "cargo",
            "pnpm" => "pnpm",
            "npm" => "npm",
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
    )?)?;
    let outdated_json = run_output(user_command(
        primary_user,
        "brew",
        &["outdated", "--greedy", "--json=v2"],
    )?)?;
    parse_brew_tools(&installed_json, &outdated_json)
}

/// Scans Mac App Store apps via `mas` when installed; returns `Ok(None)` when `mas` is absent.
pub fn scan_mas_tools(primary_user: Option<&str>) -> Result<Option<Vec<ToolItem>>, String> {
    if find_program_for_user(primary_user, "mas").is_none() {
        return Ok(None);
    }
    let list_out = run_output(user_command(primary_user, "mas", &["list"])?)?;
    let outdated_out =
        run_output(user_command(primary_user, "mas", &["outdated"])?).unwrap_or_default();
    Ok(Some(parse_mas_tools(&list_out, &outdated_out)))
}

/// Scans direct global Composer packages when `composer` is installed; returns `Ok(None)` when absent.
pub fn scan_composer_tools(primary_user: Option<&str>) -> Result<Option<Vec<ToolItem>>, String> {
    if find_program_for_user(primary_user, "composer").is_none() {
        return Ok(None);
    }
    let show_json = run_output(user_command(
        primary_user,
        "composer",
        &["global", "show", "--direct", "--format=json"],
    )?)?;
    let outdated_json = run_stdout_lossy(user_command(
        primary_user,
        "composer",
        &["global", "outdated", "--direct", "--format=json"],
    )?);
    Ok(Some(parse_composer_tools(&show_json, &outdated_json)?))
}

/// Scans direct global Bun packages when `bun` is installed; returns `Ok(None)` when absent.
pub fn scan_bun_tools(primary_user: Option<&str>) -> Result<Option<Vec<ToolItem>>, String> {
    if find_program_for_user(primary_user, "bun").is_none() {
        return Ok(None);
    }
    let list_out = run_output(user_command(primary_user, "bun", &["pm", "ls", "-g"])?)?;
    let outdated_out = run_stdout_lossy(user_command(primary_user, "bun", &["outdated", "-g"])?);
    Ok(Some(parse_bun_tools(&list_out, &outdated_out)))
}

/// Scans global Vite+ (`vp`) packages when `vp` is installed; returns `Ok(None)` when absent.
pub fn scan_vp_tools(
    primary_user: Option<&str>,
    check_outdated: bool,
) -> Result<Option<Vec<ToolItem>>, String> {
    if find_program_for_user(primary_user, "vp").is_none() {
        return Ok(None);
    }
    let list_out = run_output(user_command(primary_user, "vp", &["ls", "-g"])?)?;
    let outdated_out = if check_outdated {
        run_stdout_lossy(user_command(primary_user, "vp", &["outdated", "-g"])?)
    } else {
        String::new()
    };
    Ok(Some(parse_vp_tools(&list_out, &outdated_out)))
}

/// Scans Python CLI tools installed via `uv tool` when `uv` is installed; returns `Ok(None)` when absent.
pub fn scan_uv_tools(
    primary_user: Option<&str>,
    check_outdated: bool,
) -> Result<Option<Vec<ToolItem>>, String> {
    if find_program_for_user(primary_user, "uv").is_none() {
        return Ok(None);
    }
    let list_out = run_output(user_command(
        primary_user,
        "uv",
        &["tool", "list", "--show-paths"],
    )?)?;
    let entries = parse_uv_tool_entries(&list_out);
    let mut latest_by_norm: BTreeMap<String, String> = BTreeMap::new();
    if check_outdated {
        for entry in &entries {
            let Some(venv_dir) = entry.venv_path.as_deref() else {
                continue;
            };
            let python = std::path::Path::new(venv_dir).join("bin/python");
            if !python.exists() {
                continue;
            }
            let Some(py_str) = python.to_str() else {
                continue;
            };
            let outdated_json = run_stdout_lossy(user_command(
                primary_user,
                "uv",
                &[
                    "pip",
                    "list",
                    "--python",
                    py_str,
                    "--outdated",
                    "--format",
                    "json",
                ],
            )?);
            if let Some(latest) = parse_uv_outdated_latest(&entry.name, &outdated_json) {
                latest_by_norm.insert(normalize_pep503(&entry.name), latest);
            }
        }
    }
    Ok(Some(build_uv_tools(entries, &latest_by_norm)))
}

/// Scans Rust binaries installed via `cargo install` when `cargo` is installed; returns `Ok(None)` when absent.
pub fn scan_cargo_tools(
    primary_user: Option<&str>,
    check_outdated: bool,
) -> Result<Option<Vec<ToolItem>>, String> {
    if find_program_for_user(primary_user, "cargo").is_none() {
        return Ok(None);
    }
    let list_out = run_output(user_command(primary_user, "cargo", &["install", "--list"])?)?;
    let entries = parse_cargo_entries(&list_out);
    let mut latest_by_crate: BTreeMap<String, String> = BTreeMap::new();
    if check_outdated {
        for entry in &entries {
            if !entry.from_registry {
                continue;
            }
            let search_out = run_stdout_lossy(user_command(
                primary_user,
                "cargo",
                &["search", "--limit", "5", &entry.name],
            )?);
            if let Some(latest) = parse_cargo_search_version(&entry.name, &search_out) {
                latest_by_crate.insert(entry.name.clone(), latest);
            }
        }
    }
    Ok(Some(build_cargo_tools(entries, &latest_by_crate)))
}

/// Scans global `pnpm` packages when `pnpm` is installed; returns `Ok(None)` when absent.
pub fn scan_pnpm_tools(
    primary_user: Option<&str>,
    check_outdated: bool,
) -> Result<Option<Vec<ToolItem>>, String> {
    if find_program_for_user(primary_user, "pnpm").is_none() {
        return Ok(None);
    }
    let list_json = run_output(user_command(
        primary_user,
        "pnpm",
        &["ls", "-g", "--depth=0", "--json"],
    )?)?;
    let outdated_json = if check_outdated {
        run_stdout_lossy(user_command(
            primary_user,
            "pnpm",
            &["outdated", "-g", "--format", "json"],
        )?)
    } else {
        String::new()
    };
    Ok(Some(parse_pnpm_tools(&list_json, &outdated_json)?))
}

/// Scans global `npm` packages when `npm` is installed; returns `Ok(None)` when absent.
pub fn scan_npm_tools(
    primary_user: Option<&str>,
    check_outdated: bool,
) -> Result<Option<Vec<ToolItem>>, String> {
    if find_program_for_user(primary_user, "npm").is_none() {
        return Ok(None);
    }
    // `npm ls -g` can exit 1 on extraneous/peer warnings while still emitting valid JSON.
    let list_json = run_stdout_lossy(user_command(
        primary_user,
        "npm",
        &["ls", "-g", "--depth=0", "--json"],
    )?);
    if list_json.trim().is_empty() {
        return Ok(Some(Vec::new()));
    }
    let outdated_json = if check_outdated {
        run_stdout_lossy(user_command(
            primary_user,
            "npm",
            &["outdated", "-g", "--json"],
        )?)
    } else {
        String::new()
    };
    Ok(Some(parse_npm_tools(&list_json, &outdated_json)?))
}

/// Scans all supported macOS package managers (`brew`, `brew-cask`, `mas`, `composer`, `bun`,
/// `vp`, `uv`, `cargo`, `pnpm`, `npm`).
pub fn scan_tools(primary_user: Option<&str>) -> Result<Vec<ToolItem>, String> {
    let mut items = scan_brew_tools(primary_user)?;
    let optional_scans = [
        ("mas", scan_mas_tools(primary_user)),
        ("composer", scan_composer_tools(primary_user)),
        ("bun", scan_bun_tools(primary_user)),
        ("vp", scan_vp_tools(primary_user, true)),
        ("uv", scan_uv_tools(primary_user, true)),
        ("cargo", scan_cargo_tools(primary_user, true)),
        ("pnpm", scan_pnpm_tools(primary_user, true)),
        ("npm", scan_npm_tools(primary_user, true)),
    ];
    for (manager, result) in optional_scans {
        match result {
            Ok(Some(found)) => items.extend(found),
            Ok(None) => {}
            Err(err) => tracing::warn!(%err, manager, "macOS tool scan failed; skipping"),
        }
    }
    items.sort_by(|a, b| {
        a.name
            .to_ascii_lowercase()
            .cmp(&b.name.to_ascii_lowercase())
            .then_with(|| a.name.cmp(&b.name))
    });
    Ok(items)
}

#[derive(Deserialize)]
struct ComposerPackageList {
    #[serde(default)]
    installed: Vec<ComposerPackageEntry>,
}

#[derive(Deserialize)]
struct ComposerPackageEntry {
    name: String,
    version: String,
    #[serde(default)]
    latest: Option<String>,
}

/// Parses `composer global show --direct --format=json` and `composer global outdated --direct --format=json`.
pub fn parse_composer_tools(show_json: &str, outdated_json: &str) -> Result<Vec<ToolItem>, String> {
    let trimmed = show_json.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let installed: ComposerPackageList =
        serde_json::from_str(trimmed).map_err(|e| format!("parse composer show: {e}"))?;
    let outdated: BTreeMap<String, String> =
        serde_json::from_str::<ComposerPackageList>(outdated_json.trim())
            .map(|list| {
                list.installed
                    .into_iter()
                    .filter_map(|p| Some((p.name, p.latest?)))
                    .collect()
            })
            .unwrap_or_default();

    let mut items = Vec::with_capacity(installed.installed.len());
    for pkg in installed.installed {
        if !valid_composer_package(&pkg.name) || pkg.version.is_empty() {
            continue;
        }
        let latest = outdated
            .get(&pkg.name)
            .cloned()
            .unwrap_or_else(|| pkg.version.clone());
        let is_out = outdated
            .get(&pkg.name)
            .is_some_and(|l| l.trim_start_matches('v') != pkg.version.trim_start_matches('v'));
        items.push(ToolItem {
            name: pkg.name,
            kind: "composer".into(),
            package: None,
            current: pkg.version,
            latest,
            outdated: is_out,
            needs_quit: false,
        });
    }
    items.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(items)
}

/// Parses `bun pm ls -g` and `bun outdated -g` into global Bun [`ToolItem`] records.
pub fn parse_bun_tools(list_output: &str, outdated_output: &str) -> Vec<ToolItem> {
    let mut latest_by_pkg: BTreeMap<String, String> = BTreeMap::new();
    for line in outdated_output.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('|') || !trimmed.ends_with('|') {
            continue;
        }
        let cols: Vec<&str> = trimmed
            .trim_matches('|')
            .split('|')
            .map(str::trim)
            .collect();
        if cols.len() < 4 || cols[0].eq_ignore_ascii_case("package") || cols[0].starts_with('-') {
            continue;
        }
        let pkg = cols[0];
        let latest = cols[3];
        if valid_bun_package(pkg) && !latest.is_empty() {
            latest_by_pkg.insert(pkg.to_owned(), latest.to_owned());
        }
    }

    let mut items = Vec::new();
    for line in list_output.lines() {
        let trimmed = line.trim();
        let Some(entry) = trimmed
            .strip_prefix("├── ")
            .or_else(|| trimmed.strip_prefix("└── "))
        else {
            continue;
        };
        let Some((pkg, ver)) = entry.rsplit_once('@') else {
            continue;
        };
        let pkg = pkg.trim();
        let ver = ver.trim();
        if !valid_bun_package(pkg) || ver.is_empty() {
            continue;
        }
        let latest = latest_by_pkg
            .get(pkg)
            .cloned()
            .unwrap_or_else(|| ver.to_owned());
        let is_out = latest != ver;
        items.push(ToolItem {
            name: pkg.to_owned(),
            kind: "bun".into(),
            package: None,
            current: ver.to_owned(),
            latest,
            outdated: is_out,
            needs_quit: false,
        });
    }
    items.sort_by(|a, b| a.name.cmp(&b.name));
    items
}

/// Strips ANSI CSI escape sequences (e.g. `\x1b[94m` emitted by `vp` even on pipes).
fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for next in chars.by_ref() {
                if ('@'..='~').contains(&next) {
                    break;
                }
            }
        } else {
            out.push(ch);
        }
    }
    out
}

/// Parses `vp ls -g` and `vp outdated -g` into global Vite+ [`ToolItem`] records.
pub fn parse_vp_tools(list_output: &str, outdated_output: &str) -> Vec<ToolItem> {
    let clean_list = strip_ansi(list_output);
    let clean_outdated = strip_ansi(outdated_output);
    let mut latest_by_pkg: BTreeMap<String, String> = BTreeMap::new();
    for line in clean_outdated.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 3 {
            continue;
        }
        let pkg = cols[0];
        let latest = cols[2];
        if valid_npm_package(pkg) && !latest.is_empty() && !latest.starts_with('-') {
            latest_by_pkg.insert(pkg.to_owned(), latest.to_owned());
        }
    }

    let mut items = Vec::new();
    for line in clean_list.lines() {
        let Some(first) = line.split_whitespace().next() else {
            continue;
        };
        let Some((pkg, ver)) = first.rsplit_once('@') else {
            continue;
        };
        if !valid_npm_package(pkg) || ver.is_empty() {
            continue;
        }
        let latest = latest_by_pkg
            .get(pkg)
            .cloned()
            .unwrap_or_else(|| ver.to_owned());
        let is_out = latest != ver;
        items.push(ToolItem {
            name: pkg.to_owned(),
            kind: "vp".into(),
            package: None,
            current: ver.to_owned(),
            latest,
            outdated: is_out,
            needs_quit: false,
        });
    }
    items.sort_by(|a, b| a.name.cmp(&b.name));
    items
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UvToolEntry {
    pub name: String,
    pub version: String,
    pub venv_path: Option<String>,
}

fn normalize_pep503(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut prev_dash = false;
    for c in name.chars() {
        if matches!(c, '-' | '_' | '.') {
            if !prev_dash {
                out.push('-');
                prev_dash = true;
            }
        } else {
            out.push(c.to_ascii_lowercase());
            prev_dash = false;
        }
    }
    out
}

/// Parses `uv tool list [--show-paths]` lines into tool entries.
pub fn parse_uv_tool_entries(list_output: &str) -> Vec<UvToolEntry> {
    let mut entries = Vec::new();
    for line in list_output.lines() {
        if line.is_empty() || line.starts_with('-') || line.starts_with(char::is_whitespace) {
            continue;
        }
        let (left, venv_path) = match line.rsplit_once(" (") {
            Some((prefix, rest)) if rest.ends_with(')') => (
                prefix.trim(),
                Some(rest.trim_end_matches(')').trim().to_owned()),
            ),
            _ => (line.trim(), None),
        };
        let mut parts = left.split_whitespace();
        let Some(name) = parts.next() else {
            continue;
        };
        let Some(ver_raw) = parts.next() else {
            continue;
        };
        let version = ver_raw.strip_prefix('v').unwrap_or(ver_raw);
        if !valid_uv_package(name) || version.is_empty() {
            continue;
        }
        entries.push(UvToolEntry {
            name: name.to_owned(),
            version: version.to_owned(),
            venv_path,
        });
    }
    entries
}

#[derive(Deserialize)]
struct UvOutdatedEntry {
    name: String,
    #[serde(default)]
    latest_version: Option<String>,
}

/// Extracts the latest PyPI version for `package` from `uv pip list --outdated --format json`.
pub fn parse_uv_outdated_latest(package: &str, outdated_json: &str) -> Option<String> {
    let target = normalize_pep503(package);
    let list: Vec<UvOutdatedEntry> = serde_json::from_str(outdated_json.trim()).ok()?;
    list.into_iter()
        .find(|e| normalize_pep503(&e.name) == target)
        .and_then(|e| e.latest_version)
        .filter(|v| !v.is_empty())
}

pub fn build_uv_tools(
    entries: Vec<UvToolEntry>,
    latest_by_norm: &BTreeMap<String, String>,
) -> Vec<ToolItem> {
    let mut items: Vec<ToolItem> = entries
        .into_iter()
        .map(|entry| {
            let latest = latest_by_norm
                .get(&normalize_pep503(&entry.name))
                .cloned()
                .unwrap_or_else(|| entry.version.clone());
            let is_out = latest != entry.version;
            ToolItem {
                name: entry.name,
                kind: "uv".into(),
                package: None,
                current: entry.version,
                latest,
                outdated: is_out,
                needs_quit: false,
            }
        })
        .collect();
    items.sort_by(|a, b| a.name.cmp(&b.name));
    items
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CargoCrateEntry {
    pub name: String,
    pub version: String,
    pub from_registry: bool,
}

/// Parses `cargo install --list` lines into installed crate entries.
pub fn parse_cargo_entries(list_output: &str) -> Vec<CargoCrateEntry> {
    let mut entries = Vec::new();
    for line in list_output.lines() {
        if line.is_empty() || line.starts_with(char::is_whitespace) {
            continue;
        }
        let trimmed = line.trim().trim_end_matches(':');
        let (left, from_registry) = match trimmed.rsplit_once(" (") {
            Some((prefix, rest)) if rest.ends_with(')') => (prefix.trim(), false),
            _ => (trimmed, true),
        };
        let mut parts = left.split_whitespace();
        let Some(name) = parts.next() else {
            continue;
        };
        let Some(ver_raw) = parts.next() else {
            continue;
        };
        let version = ver_raw.strip_prefix('v').unwrap_or(ver_raw);
        if !valid_cargo_package(name) || version.is_empty() {
            continue;
        }
        entries.push(CargoCrateEntry {
            name: name.to_owned(),
            version: version.to_owned(),
            from_registry,
        });
    }
    entries
}

/// Extracts an exact crate version from `cargo search --limit 5 <crate>`.
pub fn parse_cargo_search_version(crate_name: &str, search_output: &str) -> Option<String> {
    let prefix = format!("{crate_name} = \"");
    for line in search_output.lines() {
        if let Some(rest) = line.trim().strip_prefix(&prefix)
            && let Some((ver, _)) = rest.split_once('"')
            && !ver.is_empty()
        {
            return Some(ver.to_owned());
        }
    }
    None
}

pub fn build_cargo_tools(
    entries: Vec<CargoCrateEntry>,
    latest_by_crate: &BTreeMap<String, String>,
) -> Vec<ToolItem> {
    let mut items: Vec<ToolItem> = entries
        .into_iter()
        .map(|entry| {
            let latest = latest_by_crate
                .get(&entry.name)
                .cloned()
                .unwrap_or_else(|| entry.version.clone());
            let is_out = entry.from_registry && latest != entry.version;
            ToolItem {
                name: entry.name,
                kind: "cargo".into(),
                package: None,
                current: entry.version,
                latest,
                outdated: is_out,
                needs_quit: false,
            }
        })
        .collect();
    items.sort_by(|a, b| a.name.cmp(&b.name));
    items
}

#[derive(Deserialize)]
struct PnpmListEntry {
    #[serde(default)]
    dependencies: BTreeMap<String, NpmDepEntry>,
}

#[derive(Deserialize)]
struct NpmListRoot {
    #[serde(default)]
    dependencies: BTreeMap<String, NpmDepEntry>,
}

#[derive(Deserialize)]
struct NpmDepEntry {
    #[serde(default)]
    version: Option<String>,
}

#[derive(Deserialize)]
struct NpmOutdatedEntry {
    #[serde(default)]
    latest: Option<String>,
}

fn parse_npm_outdated_map(outdated_json: &str) -> BTreeMap<String, String> {
    serde_json::from_str::<BTreeMap<String, NpmOutdatedEntry>>(outdated_json.trim())
        .map(|map| {
            map.into_iter()
                .filter_map(|(k, v)| Some((k, v.latest.filter(|l| !l.is_empty())?)))
                .collect()
        })
        .unwrap_or_default()
}

fn build_npm_like_tools(
    kind: &str,
    deps: BTreeMap<String, NpmDepEntry>,
    outdated_json: &str,
) -> Vec<ToolItem> {
    let outdated = parse_npm_outdated_map(outdated_json);
    let mut items = Vec::with_capacity(deps.len());
    for (pkg, dep) in deps {
        let Some(ver) = dep.version.filter(|v| !v.is_empty()) else {
            continue;
        };
        if !valid_npm_package(&pkg) {
            continue;
        }
        let is_linked = ver.starts_with("link:") || ver.starts_with("file:");
        let latest = if is_linked {
            ver.clone()
        } else {
            outdated.get(&pkg).cloned().unwrap_or_else(|| ver.clone())
        };
        let is_out = !is_linked && latest != ver;
        items.push(ToolItem {
            name: pkg,
            kind: kind.into(),
            package: None,
            current: ver,
            latest,
            outdated: is_out,
            needs_quit: false,
        });
    }
    items.sort_by(|a, b| a.name.cmp(&b.name));
    items
}

/// Parses `pnpm ls -g --depth=0 --json` and `pnpm outdated -g --format json`.
pub fn parse_pnpm_tools(list_json: &str, outdated_json: &str) -> Result<Vec<ToolItem>, String> {
    let trimmed = list_json.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let roots: Vec<PnpmListEntry> =
        serde_json::from_str(trimmed).map_err(|e| format!("parse pnpm ls: {e}"))?;
    let mut deps = BTreeMap::new();
    for root in roots {
        deps.extend(root.dependencies);
    }
    Ok(build_npm_like_tools("pnpm", deps, outdated_json))
}

/// Parses `npm ls -g --depth=0 --json` and `npm outdated -g --json`.
pub fn parse_npm_tools(list_json: &str, outdated_json: &str) -> Result<Vec<ToolItem>, String> {
    let trimmed = list_json.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let root: NpmListRoot =
        serde_json::from_str(trimmed).map_err(|e| format!("parse npm ls: {e}"))?;
    Ok(build_npm_like_tools(
        "npm",
        root.dependencies,
        outdated_json,
    ))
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
                "composer" => "composer",
                "bun" => "bun",
                "vp" => "vp",
                "uv" => "uv",
                "cargo" => "cargo",
                "pnpm" => "pnpm",
                "npm" => "npm",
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
    let out = run_output(user_command(primary_user, "brew", &["services", "list"])?)?;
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
        "composer" => scan_composer_tools(primary_user).ok()??,
        "bun" => scan_bun_tools(primary_user).ok()??,
        "vp" => scan_vp_tools(primary_user, false).ok()??,
        "uv" => scan_uv_tools(primary_user, false).ok()??,
        "cargo" => scan_cargo_tools(primary_user, false).ok()??,
        "pnpm" => scan_pnpm_tools(primary_user, false).ok()??,
        "npm" => scan_npm_tools(primary_user, false).ok()??,
        _ => return None,
    };
    let expected_kind = match manager {
        "brew-cask" => "cask",
        "mas" => "mas",
        "composer" => "composer",
        "bun" => "bun",
        "vp" => "vp",
        "uv" => "uv",
        "cargo" => "cargo",
        "pnpm" => "pnpm",
        "npm" => "npm",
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
            )?)
        }
        "brew-cask" => {
            if !valid_brew_token(package) {
                return Err(format!("invalid package name: {package}"));
            }
            run_output(user_command(
                primary_user,
                "brew",
                &["upgrade", "--cask", "--greedy", package],
            )?)
        }
        "mas" => {
            if !valid_mas_id(package) {
                return Err(format!("invalid mas app id: {package}"));
            }
            run_output(user_command(primary_user, "mas", &["upgrade", package])?)
        }
        "composer" => {
            if !valid_composer_package(package) {
                return Err(format!("invalid composer package: {package}"));
            }
            run_output(user_command(
                primary_user,
                "composer",
                &["global", "update", package],
            )?)
        }
        "bun" => {
            if !valid_bun_package(package) {
                return Err(format!("invalid bun package: {package}"));
            }
            run_output(user_command(
                primary_user,
                "bun",
                &["update", "-g", "--latest", package],
            )?)
        }
        "vp" => {
            if !valid_npm_package(package) {
                return Err(format!("invalid vp package: {package}"));
            }
            run_output(user_command(
                primary_user,
                "vp",
                &["update", "-g", "--latest", package],
            )?)
        }
        "uv" => {
            if !valid_uv_package(package) {
                return Err(format!("invalid uv package: {package}"));
            }
            run_output(user_command(
                primary_user,
                "uv",
                &["tool", "upgrade", package],
            )?)
        }
        "cargo" => {
            if !valid_cargo_package(package) {
                return Err(format!("invalid cargo crate: {package}"));
            }
            run_output(user_command(primary_user, "cargo", &["install", package])?)
        }
        "pnpm" => {
            if !valid_npm_package(package) {
                return Err(format!("invalid pnpm package: {package}"));
            }
            run_output(user_command(
                primary_user,
                "pnpm",
                &["update", "-g", "--latest", package],
            )?)
        }
        "npm" => {
            if !valid_npm_package(package) {
                return Err(format!("invalid npm package: {package}"));
            }
            let spec = format!("{package}@latest");
            run_output(user_command(
                primary_user,
                "npm",
                &["install", "-g", &spec],
            )?)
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
            )?)
        }
        "brew-cask" => {
            if !valid_brew_token(package) {
                return Err(format!("invalid package name: {package}"));
            }
            run_output(user_command(
                primary_user,
                "brew",
                &["install", "--cask", "--adopt", package],
            )?)
        }
        "mas" => {
            if !valid_mas_id(package) {
                return Err(format!("invalid mas app id: {package}"));
            }
            run_output(user_command(primary_user, "mas", &["install", package])?)
        }
        "composer" => {
            if !valid_composer_package(package) {
                return Err(format!("invalid composer package: {package}"));
            }
            run_output(user_command(
                primary_user,
                "composer",
                &["global", "require", package],
            )?)
        }
        "bun" => {
            if !valid_bun_package(package) {
                return Err(format!("invalid bun package: {package}"));
            }
            run_output(user_command(primary_user, "bun", &["add", "-g", package])?)
        }
        "vp" => {
            if !valid_npm_package(package) {
                return Err(format!("invalid vp package: {package}"));
            }
            run_output(user_command(primary_user, "vp", &["add", "-g", package])?)
        }
        "uv" => {
            if !valid_uv_package(package) {
                return Err(format!("invalid uv package: {package}"));
            }
            run_output(user_command(
                primary_user,
                "uv",
                &["tool", "install", package],
            )?)
        }
        "cargo" => {
            if !valid_cargo_package(package) {
                return Err(format!("invalid cargo crate: {package}"));
            }
            run_output(user_command(primary_user, "cargo", &["install", package])?)
        }
        "pnpm" => {
            if !valid_npm_package(package) {
                return Err(format!("invalid pnpm package: {package}"));
            }
            run_output(user_command(primary_user, "pnpm", &["add", "-g", package])?)
        }
        "npm" => {
            if !valid_npm_package(package) {
                return Err(format!("invalid npm package: {package}"));
            }
            run_output(user_command(
                primary_user,
                "npm",
                &["install", "-g", package],
            )?)
        }
        other => Err(format!("unsupported macOS tool manager: {other}")),
    }
}

/// Installs `package` at exactly `version` with a manager that pins versions
/// ([`orbit_proto::tool_pins::macos_pins_exact_version`]), moving an installed copy to that version.
pub fn install_tool_version(
    primary_user: Option<&str>,
    manager: &str,
    package: &str,
    version: &str,
) -> Result<String, String> {
    if !orbit_proto::tool_pins::valid_exact_version(version) {
        return Err(format!("invalid exact version: {version}"));
    }
    let args = pinned_install_args(manager, package, version)?;
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    run_output(user_command(primary_user, manager, &args)?)
}

/// The arguments that install `package@version` globally with `manager`.
fn pinned_install_args(manager: &str, package: &str, version: &str) -> Result<Vec<String>, String> {
    let valid = match manager {
        "bun" => valid_bun_package(package),
        "vp" | "pnpm" | "npm" => valid_npm_package(package),
        other => {
            return Err(format!(
                "{other} does not install an exact version on macOS"
            ));
        }
    };
    if !valid {
        return Err(format!("invalid {manager} package: {package}"));
    }
    let spec = format!("{package}@{version}");
    let verb = if manager == "npm" { "install" } else { "add" };
    Ok(vec![verb.into(), "-g".into(), spec])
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
            )?)?;
            // Clean up any transitive library dependencies no longer needed by other formulae.
            let _ = run_output(user_command(primary_user, "brew", &["autoremove"])?);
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
            )?)
        }
        "mas" => {
            if !valid_mas_id(package) {
                return Err(format!("invalid mas app id: {package}"));
            }
            run_output(user_command(primary_user, "mas", &["uninstall", package])?)
        }
        "composer" => {
            if !valid_composer_package(package) {
                return Err(format!("invalid composer package: {package}"));
            }
            run_output(user_command(
                primary_user,
                "composer",
                &["global", "remove", package],
            )?)
        }
        "bun" => {
            if !valid_bun_package(package) {
                return Err(format!("invalid bun package: {package}"));
            }
            run_output(user_command(
                primary_user,
                "bun",
                &["remove", "-g", package],
            )?)
        }
        "vp" => {
            if !valid_npm_package(package) {
                return Err(format!("invalid vp package: {package}"));
            }
            run_output(user_command(
                primary_user,
                "vp",
                &["remove", "-g", package],
            )?)
        }
        "uv" => {
            if !valid_uv_package(package) {
                return Err(format!("invalid uv package: {package}"));
            }
            run_output(user_command(
                primary_user,
                "uv",
                &["tool", "uninstall", package],
            )?)
        }
        "cargo" => {
            if !valid_cargo_package(package) {
                return Err(format!("invalid cargo crate: {package}"));
            }
            run_output(user_command(
                primary_user,
                "cargo",
                &["uninstall", package],
            )?)
        }
        "pnpm" => {
            if !valid_npm_package(package) {
                return Err(format!("invalid pnpm package: {package}"));
            }
            run_output(user_command(
                primary_user,
                "pnpm",
                &["remove", "-g", package],
            )?)
        }
        "npm" => {
            if !valid_npm_package(package) {
                return Err(format!("invalid npm package: {package}"));
            }
            run_output(user_command(
                primary_user,
                "npm",
                &["uninstall", "-g", package],
            )?)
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
    )?)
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
    use super::*;

    #[test]
    fn pinned_installs_name_the_exact_version() {
        assert_eq!(
            pinned_install_args("npm", "@scope/tool", "1.2.3").unwrap(),
            ["install", "-g", "@scope/tool@1.2.3"]
        );
        for manager in ["pnpm", "bun", "vp"] {
            assert_eq!(
                pinned_install_args(manager, "tool", "2.0.0-beta.1").unwrap(),
                ["add", "-g", "tool@2.0.0-beta.1"]
            );
        }
        assert!(pinned_install_args("brew", "jq", "1.7").is_err());
        assert!(pinned_install_args("npm", "../evil", "1.0.0").is_err());
        assert!(install_tool_version(None, "npm", "tool", "^1").is_err());
    }

    #[test]
    fn privileged_commands_require_an_unprivileged_account() {
        for name in [
            None,
            Some("root"),
            Some("#0"),
            Some(""),
            Some("-u"),
            Some("a/b"),
            Some("a b"),
            Some("é"),
            Some("orbit-no-such-account"),
        ] {
            assert!(
                command_for_identity(true, name, "mas", &["list"]).is_err(),
                "{name:?}"
            );
        }
        let account = resolve_unprivileged_user("daemon").unwrap();
        let command = command_for_identity(true, Some("daemon"), "mas", &["list"]).unwrap();
        assert_eq!(command.get_program(), "/usr/bin/sudo");
        let args: Vec<_> = command
            .get_args()
            .map(|arg| arg.to_str().unwrap())
            .collect();
        assert_eq!(
            args,
            [
                "-n",
                "-H",
                "-u",
                &format!("#{}", account.uid),
                "--",
                "/usr/bin/env",
                &format!("PATH={}", user_path(Some(&account.home))),
                "mas",
                "list"
            ]
        );
        assert_eq!(
            command_for_identity(false, None, "mas", &["list"])
                .unwrap()
                .get_program(),
            "mas"
        );
    }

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
