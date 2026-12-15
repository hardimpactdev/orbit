//! macOS Homebrew & `brew services` observers, resource metrics, and maintenance executors.

use std::collections::{BTreeMap, HashSet};
use std::ffi::{CStr, CString};
use std::mem::MaybeUninit;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::ptr;
use std::time::{Duration, Instant};

use chrono::Utc;
use orbit_proto::state::ToolUpdateState;
use serde::{Deserialize, Serialize};

/// Whether a macOS Tool scan stays strictly local or also queries upstream registries for newer
/// versions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanMode {
    LocalOnly,
    WithOutdated,
}

/// Result of scanning all supported macOS Tool Managers.
#[derive(Debug, Clone, Default)]
pub struct FullToolScan {
    pub items: Vec<ToolItem>,
    /// Managers whose installed package list was observed successfully.
    pub observed_managers: Vec<String>,
    /// Managers whose upstream outdated check succeeded (`manager -> package -> ToolUpdateState`).
    ///
    /// An empty inner map means the manager was checked and had zero outdated packages; a manager
    /// absent from this map was either not checked (`LocalOnly`) or failed its check.
    pub tool_updates: BTreeMap<String, BTreeMap<String, ToolUpdateState>>,
}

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

impl UnprivilegedUser {
    pub fn home(&self) -> &str {
        &self.home
    }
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
    command_for_identity(is_root(), primary_user, &[], program, args)
}

/// Keeps a read-only `brew` command read-only: no automatic `brew update` (which writes the
/// Homebrew checkout and takes its lock) and no environment hints.
const BREW_READ_ENV: [(&str, &str); 2] = [
    ("HOMEBREW_NO_AUTO_UPDATE", "1"),
    ("HOMEBREW_NO_ENV_HINTS", "1"),
];

/// A read-only `brew` command (`info`, `outdated`, `list`, `services list`, `--prefix`) as
/// `primary_user`. Periodic scans run it, so it must never start a `brew update`.
pub fn brew_read_command(primary_user: Option<&str>, args: &[&str]) -> Result<Command, String> {
    command_for_identity(is_root(), primary_user, &BREW_READ_ENV, "brew", args)
}

/// The home folder of the account that runs user commands: `primary_user`'s as root, else `HOME`.
fn user_home(root: bool, primary_user: Option<&str>) -> Result<Option<String>, String> {
    if root {
        return Ok(Some(primary_account(primary_user)?.home));
    }
    Ok(std::env::var("HOME").ok().filter(|h| !h.is_empty()))
}

/// `program` with `args` as `primary_user` (as root) or this user, with the user's package
/// manager `PATH` and `env` set.
fn command_for_identity(
    root: bool,
    primary_user: Option<&str>,
    env: &[(&str, &str)],
    program: &str,
    args: &[&str],
) -> Result<Command, String> {
    let path = user_path(user_home(root, primary_user)?.as_deref());
    command_with_path(root, primary_user, &path, env, program, args)
}

/// [`command_for_identity`] with an explicit `PATH`.
fn command_with_path(
    root: bool,
    primary_user: Option<&str>,
    path: &str,
    env: &[(&str, &str)],
    program: &str,
    args: &[&str],
) -> Result<Command, String> {
    let mut cmd = if root {
        let account = primary_account(primary_user)?;
        let mut cmd = Command::new("/usr/bin/sudo");
        cmd.args([
            "-n",
            "-H",
            "-u",
            &format!("#{}", account.uid),
            "--",
            "/usr/bin/env",
            &format!("PATH={path}"),
        ]);
        // sudo resets the environment, so the variables go through `env`.
        cmd.args(env.iter().map(|(key, value)| format!("{key}={value}")));
        cmd.arg(program);
        cmd
    } else {
        let mut cmd = Command::new(program);
        cmd.env("PATH", path);
        cmd.envs(env.iter().copied());
        cmd
    };
    cmd.args(args);
    Ok(cmd)
}

/// The bound on one tool command: an install, such as `cargo install`, can build for many minutes.
const TOOL_COMMAND_LIMIT: std::time::Duration = std::time::Duration::from_secs(60 * 60);
/// The bound on one read-only check, such as an `outdated` or search query.
const CHECK_COMMAND_LIMIT: std::time::Duration = std::time::Duration::from_secs(10 * 60);
/// The most output kept from one command: `brew info --json=v2 --installed` grows with each package. Past it the command
/// is killed and fails, so a cut JSON answer is never parsed.
const COMMAND_OUTPUT_LIMIT: usize = 32 * 1024 * 1024;

/// Runs `cmd` through `orbit-command`: in a process group of its own that is killed whole at `limit`, with capped output.
fn run_bounded(cmd: Command, limit: std::time::Duration) -> Result<Output, String> {
    let mut command = orbit_command::BoundedCommand::from_std(cmd, limit);
    command
        .output_limit(COMMAND_OUTPUT_LIMIT)
        .on_overflow(orbit_command::Overflow::Kill);
    match command.run() {
        Ok(out) => Ok(Output {
            status: out.status,
            stdout: out.stdout,
            stderr: out.stderr,
        }),
        Err(orbit_command::Error::Spawn(e)) => Err(format!("spawn failed: {e}")),
        Err(orbit_command::Error::TimedOut(_)) => {
            Err(format!("timed out after {}s", limit.as_secs()))
        }
        Err(e) => Err(e.to_string()),
    }
}

/// Runs `cmd` and returns stdout even when the command exits non-zero (e.g. `outdated` checks).
fn run_stdout_lossy(cmd: Command) -> String {
    run_bounded(cmd, CHECK_COMMAND_LIMIT)
        .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
        .unwrap_or_default()
}

pub fn run_output(cmd: Command) -> Result<String, String> {
    let out = run_bounded(cmd, TOOL_COMMAND_LIMIT)?;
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

/// A Homebrew formula, cask or service name: `name` or `user/tap/name`. Each segment starts with
/// a letter or digit and holds only `[A-Za-z0-9._@-]`, never `..` and never a `.rb` ending, so a
/// local formula file (`/tmp/evil.rb`, `./foo.rb`, `../foo`), a URL or an option is refused.
pub fn valid_brew_token(name: &str) -> bool {
    let segment_ok = |s: &str| {
        s.starts_with(|c: char| c.is_ascii_alphanumeric())
            && !s.contains("..")
            && !s.to_ascii_lowercase().ends_with(".rb")
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'@' | b'.'))
    };
    let segments = name.split('/').count();
    (1..=128).contains(&name.len()) && matches!(segments, 1 | 3) && name.split('/').all(segment_ok)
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

pub fn scan_brew_tools(
    primary_user: Option<&str>,
    mode: ScanMode,
) -> Result<Vec<ToolItem>, String> {
    let installed_json = run_output(brew_read_command(
        primary_user,
        &["info", "--installed", "--json=v2"],
    )?)?;
    let outdated_json = match mode {
        ScanMode::WithOutdated => run_output(brew_read_command(
            primary_user,
            &["outdated", "--greedy", "--json=v2"],
        )?)?,
        ScanMode::LocalOnly => r#"{"formulae":[],"casks":[]}"#.to_owned(),
    };
    parse_brew_tools(&installed_json, &outdated_json)
}

/// Scans Mac App Store apps via `mas` when installed; returns `Ok(None)` when `mas` is absent.
pub fn scan_mas_tools(
    primary_user: Option<&str>,
    mode: ScanMode,
) -> Result<Option<Vec<ToolItem>>, String> {
    if find_program_for_user(primary_user, "mas").is_none() {
        return Ok(None);
    }
    let list_out = run_output(user_command(primary_user, "mas", &["list"])?)?;
    let outdated_out = match mode {
        ScanMode::WithOutdated => run_output(user_command(primary_user, "mas", &["outdated"])?)?,
        ScanMode::LocalOnly => String::new(),
    };
    Ok(Some(parse_mas_tools(&list_out, &outdated_out)))
}

/// Scans direct global Composer packages when `composer` is installed; returns `Ok(None)` when absent.
pub fn scan_composer_tools(
    primary_user: Option<&str>,
    mode: ScanMode,
) -> Result<Option<Vec<ToolItem>>, String> {
    if find_program_for_user(primary_user, "composer").is_none() {
        return Ok(None);
    }
    let show_json = run_output(user_command(
        primary_user,
        "composer",
        &["global", "show", "--direct", "--format=json"],
    )?)?;
    let outdated_json = match mode {
        ScanMode::WithOutdated => run_stdout_lossy(user_command(
            primary_user,
            "composer",
            &["global", "outdated", "--direct", "--format=json"],
        )?),
        ScanMode::LocalOnly => String::new(),
    };
    Ok(Some(parse_composer_tools(&show_json, &outdated_json)?))
}

/// Scans direct global Bun packages when `bun` is installed; returns `Ok(None)` when absent.
pub fn scan_bun_tools(
    primary_user: Option<&str>,
    mode: ScanMode,
) -> Result<Option<Vec<ToolItem>>, String> {
    if find_program_for_user(primary_user, "bun").is_none() {
        return Ok(None);
    }
    let list_out = run_output(user_command(primary_user, "bun", &["pm", "ls", "-g"])?)?;
    let outdated_out = match mode {
        ScanMode::WithOutdated => {
            run_stdout_lossy(user_command(primary_user, "bun", &["outdated", "-g"])?)
        }
        ScanMode::LocalOnly => String::new(),
    };
    Ok(Some(parse_bun_tools(&list_out, &outdated_out)))
}

/// Scans global Vite+ (`vp`) packages when `vp` is installed; returns `Ok(None)` when absent.
pub fn scan_vp_tools(
    primary_user: Option<&str>,
    mode: ScanMode,
) -> Result<Option<Vec<ToolItem>>, String> {
    if find_program_for_user(primary_user, "vp").is_none() {
        return Ok(None);
    }
    let list_out = run_output(user_command(primary_user, "vp", &["ls", "-g"])?)?;
    let outdated_out = match mode {
        ScanMode::WithOutdated => {
            run_stdout_lossy(user_command(primary_user, "vp", &["outdated", "-g"])?)
        }
        ScanMode::LocalOnly => String::new(),
    };
    Ok(Some(parse_vp_tools(&list_out, &outdated_out)))
}

/// Scans Python CLI tools installed via `uv tool` when `uv` is installed; returns `Ok(None)` when absent.
pub fn scan_uv_tools(
    primary_user: Option<&str>,
    mode: ScanMode,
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
    if mode == ScanMode::WithOutdated {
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
    mode: ScanMode,
) -> Result<Option<Vec<ToolItem>>, String> {
    if find_program_for_user(primary_user, "cargo").is_none() {
        return Ok(None);
    }
    let list_out = run_output(user_command(primary_user, "cargo", &["install", "--list"])?)?;
    let entries = parse_cargo_entries(&list_out);
    let mut latest_by_crate: BTreeMap<String, String> = BTreeMap::new();
    if mode == ScanMode::WithOutdated {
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
    mode: ScanMode,
) -> Result<Option<Vec<ToolItem>>, String> {
    if find_program_for_user(primary_user, "pnpm").is_none() {
        return Ok(None);
    }
    let list_json = run_output(user_command(
        primary_user,
        "pnpm",
        &["ls", "-g", "--depth=0", "--json"],
    )?)?;
    let outdated_json = match mode {
        ScanMode::WithOutdated => run_stdout_lossy(user_command(
            primary_user,
            "pnpm",
            &["outdated", "-g", "--format", "json"],
        )?),
        ScanMode::LocalOnly => String::new(),
    };
    Ok(Some(parse_pnpm_tools(&list_json, &outdated_json)?))
}

/// Scans global `npm` packages when `npm` is installed; returns `Ok(None)` when absent.
pub fn scan_npm_tools(
    primary_user: Option<&str>,
    mode: ScanMode,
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
    let outdated_json = match mode {
        ScanMode::WithOutdated => run_stdout_lossy(user_command(
            primary_user,
            "npm",
            &["outdated", "-g", "--json"],
        )?),
        ScanMode::LocalOnly => String::new(),
    };
    Ok(Some(parse_npm_tools(&list_json, &outdated_json)?))
}

/// Scans all supported macOS package managers (`brew`, `brew-cask`, `mas`, `composer`, `bun`,
/// `vp`, `uv`, `cargo`, `pnpm`, `npm`), optionally checking upstream update availability.
pub fn scan_all_tools(primary_user: Option<&str>, mode: ScanMode) -> Result<FullToolScan, String> {
    let mut scan = FullToolScan::default();
    match scan_brew_tools(primary_user, mode) {
        Ok(brew_items) => {
            scan.observed_managers.push("brew".into());
            scan.observed_managers.push("brew-cask".into());
            if mode == ScanMode::WithOutdated {
                record_manager_updates(&mut scan.tool_updates, "brew", &brew_items);
                record_manager_updates(&mut scan.tool_updates, "brew-cask", &brew_items);
            }
            scan.items.extend(brew_items);
        }
        Err(err) => {
            if mode == ScanMode::WithOutdated {
                // Fall back to local-only Homebrew scan if `brew outdated` failed (for example offline).
                tracing::warn!(%err, "brew outdated check failed; falling back to local inventory");
                if let Ok(brew_items) = scan_brew_tools(primary_user, ScanMode::LocalOnly) {
                    scan.observed_managers.push("brew".into());
                    scan.observed_managers.push("brew-cask".into());
                    scan.items.extend(brew_items);
                }
            } else {
                tracing::warn!(%err, "brew scan failed");
            }
        }
    }
    let optional_scans = [
        ("mas", scan_mas_tools(primary_user, mode)),
        ("composer", scan_composer_tools(primary_user, mode)),
        ("bun", scan_bun_tools(primary_user, mode)),
        ("vp", scan_vp_tools(primary_user, mode)),
        ("uv", scan_uv_tools(primary_user, mode)),
        ("cargo", scan_cargo_tools(primary_user, mode)),
        ("pnpm", scan_pnpm_tools(primary_user, mode)),
        ("npm", scan_npm_tools(primary_user, mode)),
    ];
    for (manager, result) in optional_scans {
        match result {
            Ok(Some(found)) => {
                scan.observed_managers.push(manager.into());
                if mode == ScanMode::WithOutdated {
                    record_manager_updates(&mut scan.tool_updates, manager, &found);
                }
                scan.items.extend(found);
            }
            Ok(None) => {}
            Err(err) => {
                tracing::warn!(%err, manager, "macOS tool scan failed; skipping");
                if mode == ScanMode::WithOutdated
                    && manager == "mas"
                    && let Ok(Some(local_mas)) = scan_mas_tools(primary_user, ScanMode::LocalOnly)
                {
                    scan.observed_managers.push("mas".into());
                    scan.items.extend(local_mas);
                }
            }
        }
    }
    scan.items.sort_by(|a, b| {
        a.name
            .to_ascii_lowercase()
            .cmp(&b.name.to_ascii_lowercase())
            .then_with(|| a.name.cmp(&b.name))
    });
    Ok(scan)
}

fn record_manager_updates(
    out: &mut BTreeMap<String, BTreeMap<String, ToolUpdateState>>,
    manager: &str,
    items: &[ToolItem],
) {
    let entry = out.entry(manager.to_owned()).or_default();
    for item in items
        .iter()
        .filter(|i| i.manager() == manager && i.outdated)
    {
        entry.insert(
            item.package_key().to_owned(),
            ToolUpdateState {
                available_version: Some(item.latest.clone()),
                needs_quit: item.needs_quit,
            },
        );
    }
}

/// Overlays cached upstream update availability onto local-only scanned tools so fast refreshes
/// keep displaying the latest known `available_version`, `outdated`, and `needs_quit` flags.
pub fn apply_cached_updates(
    items: &mut [ToolItem],
    cached: &BTreeMap<String, BTreeMap<String, ToolUpdateState>>,
) {
    for item in items {
        let Some(mgr_updates) = cached.get(item.manager()) else {
            continue;
        };
        if let Some(update) = mgr_updates.get(item.package_key())
            && let Some(available) = update.available_version.as_deref()
            && available != item.current
        {
            item.latest = available.to_owned();
            item.outdated = true;
            item.needs_quit = update.needs_quit;
        } else {
            item.latest.clone_from(&item.current);
            item.outdated = false;
            item.needs_quit = false;
        }
    }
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

/// A PyPI name in PEP 503 normal form: runs of `-`, `_` and `.` become one `-`, ASCII lowercase.
pub fn normalize_pep503(name: &str) -> String {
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

/// Whether `a` and `b` name the same package of `manager`. PyPI names (`uv`) compare in PEP 503
/// normal form, so `PyYAML`, `pyyaml` and `py_yaml`-style spellings match.
pub fn same_package(manager: &str, a: &str, b: &str) -> bool {
    if manager == "uv" {
        normalize_pep503(a) == normalize_pep503(b)
    } else {
        a == b
    }
}

/// Keeps only scanned tools that are explicitly adopted/managed in the Gateway.
pub fn filter_managed_tools(
    items: Vec<ToolItem>,
    managed: &[orbit_proto::managed::Tool],
) -> Vec<ToolItem> {
    items
        .into_iter()
        .filter_map(|mut item| {
            let manager = item.manager();
            let adopted = managed.iter().find(|t| {
                t.manager == manager && same_package(manager, &t.package, item.package_key())
            })?;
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
                .find(|t| t.manager == manager && same_package(manager, &t.package, pkg))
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
    let out = run_output(brew_read_command(primary_user, &["services", "list"])?)?;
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
        "brew" | "brew-cask" => scan_brew_tools(primary_user, ScanMode::LocalOnly).ok()?,
        "mas" => scan_mas_tools(primary_user, ScanMode::LocalOnly).ok()??,
        "composer" => scan_composer_tools(primary_user, ScanMode::LocalOnly).ok()??,
        "bun" => scan_bun_tools(primary_user, ScanMode::LocalOnly).ok()??,
        "vp" => scan_vp_tools(primary_user, ScanMode::LocalOnly).ok()??,
        "uv" => scan_uv_tools(primary_user, ScanMode::LocalOnly).ok()??,
        "cargo" => scan_cargo_tools(primary_user, ScanMode::LocalOnly).ok()??,
        "pnpm" => scan_pnpm_tools(primary_user, ScanMode::LocalOnly).ok()??,
        "npm" => scan_npm_tools(primary_user, ScanMode::LocalOnly).ok()??,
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
        .find(|item| {
            item.kind == expected_kind && same_package(manager, item.package_key(), package)
        })
        .map(|item| item.current)
}

/// How long one `vp` global package's `postinstall` script may run.
const VP_POSTINSTALL_TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// How long a timed-out command has to end after `SIGTERM` before it is killed.
const TERMINATE_GRACE: Duration = Duration::from_secs(10);

/// The `postinstall` script of a global `vp` package, found in its install folder.
///
/// Vite+ (`vp` 0.2.6) skips lifecycle scripts on `vp add -g` and `vp update -g`, even with
/// `--allow-build`. Packages whose binary their `postinstall` unpacks (`@anthropic-ai/claude-code`'s
/// `install.cjs`, `@opencode/cli`'s `postinstall.mjs`) are then installed but do not run, so the
/// agent runs the script itself, as npm would.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VpPostinstall {
    pub package: String,
    pub version: String,
    /// The package folder, `<packages>/<package><install id>/lib/node_modules/<package>`.
    pub dir: PathBuf,
    pub script: String,
    /// The Node.js version `vp` installed the package with.
    pub node: Option<String>,
}

/// `vp`'s record of one global package: `<packages>/<package>.json`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct VpPackageRecord {
    install_id: String,
    #[serde(default)]
    platform: Option<VpPlatform>,
}

#[derive(Deserialize)]
struct VpPlatform {
    #[serde(default)]
    node: Option<String>,
}

#[derive(Deserialize)]
struct NpmManifest {
    name: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    scripts: BTreeMap<String, serde_json::Value>,
}

/// The folder that holds `vp`'s global packages for the account at `home`: `$VP_HOME/packages`
/// in non-root dev mode when set, else `<home>/.vite-plus/packages`.
fn vp_packages_root(root: bool, home: &str) -> PathBuf {
    let vp_home = (!root)
        .then(|| std::env::var("VP_HOME").ok())
        .flatten()
        .filter(|h| !h.is_empty())
        .map_or_else(|| Path::new(home).join(".vite-plus"), PathBuf::from);
    vp_home.join("packages")
}

/// `#` and 1-64 of `[A-Za-z0-9-]`, as `vp` names an install.
fn valid_vp_install_id(id: &str) -> bool {
    id.strip_prefix('#').is_some_and(|rest| {
        (1..=64).contains(&rest.len())
            && rest.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    })
}

fn valid_node_version(version: &str) -> bool {
    (1..=32).contains(&version.len())
        && version.starts_with(|c: char| c.is_ascii_digit())
        && version.bytes().all(|b| b.is_ascii_digit() || b == b'.')
}

/// Canonicalizes `path` and checks that it lies inside `inside` (already canonical).
fn canonical_inside(path: &Path, inside: &Path, what: &str) -> Result<PathBuf, String> {
    let canonical = path
        .canonicalize()
        .map_err(|e| format!("vp {what} {}: {e}", path.display()))?;
    if canonical == inside || !canonical.starts_with(inside) {
        return Err(format!(
            "vp {what} {} lies outside {}",
            canonical.display(),
            inside.display()
        ));
    }
    Ok(canonical)
}

/// Finds the `postinstall` script of global `vp` package `package` under `packages`. `Ok(None)`
/// when the package has none. The package folder must stay inside its install's `node_modules`
/// and that inside `packages`, after symlinks; a record or manifest that does not match the
/// package is refused.
pub fn find_vp_postinstall(
    packages: &Path,
    package: &str,
) -> Result<Option<VpPostinstall>, String> {
    if !valid_npm_package(package) {
        return Err(format!("invalid vp package: {package}"));
    }
    let root = packages
        .canonicalize()
        .map_err(|e| format!("vp packages folder {}: {e}", packages.display()))?;
    let record_path = canonical_inside(
        &packages.join(format!("{package}.json")),
        &root,
        "package record",
    )?;
    let record: VpPackageRecord = serde_json::from_slice(
        &std::fs::read(&record_path).map_err(|e| format!("read {}: {e}", record_path.display()))?,
    )
    .map_err(|e| format!("parse {}: {e}", record_path.display()))?;
    if !valid_vp_install_id(&record.install_id) {
        return Err(format!(
            "vp package record {} has an invalid install id",
            record_path.display()
        ));
    }
    let modules = canonical_inside(
        &packages
            .join(format!("{package}{}", record.install_id))
            .join("lib/node_modules"),
        &root,
        "node_modules",
    )?;
    let dir = canonical_inside(&modules.join(package), &modules, "package folder")?;
    let manifest_path = canonical_inside(&dir.join("package.json"), &dir, "package.json")?;
    let manifest: NpmManifest = serde_json::from_slice(
        &std::fs::read(&manifest_path)
            .map_err(|e| format!("read {}: {e}", manifest_path.display()))?,
    )
    .map_err(|e| format!("parse {}: {e}", manifest_path.display()))?;
    if manifest.name != package {
        return Err(format!(
            "{} names {}, not {package}",
            manifest_path.display(),
            manifest.name
        ));
    }
    let Some(script) = manifest
        .scripts
        .get("postinstall")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Ok(None);
    };
    let node = record
        .platform
        .and_then(|p| p.node)
        .filter(|v| valid_node_version(v));
    Ok(Some(VpPostinstall {
        package: package.to_owned(),
        version: manifest.version,
        dir,
        script: script.to_owned(),
        node,
    }))
}

/// The command that runs `post`'s script with the Node.js version `vp` installed it with.
fn vp_postinstall_argv(post: &VpPostinstall) -> Vec<String> {
    let mut argv: Vec<String> = vec!["vp".into(), "env".into(), "exec".into()];
    if let Some(node) = &post.node {
        argv.extend(["--node".into(), node.clone()]);
    }
    argv.extend(["/bin/sh".into(), "-c".into(), post.script.clone()]);
    argv
}

/// Runs `argv` for `post` in its package folder as `primary_user`, with the user's `PATH` behind
/// the package's own `node_modules/.bin` and npm's lifecycle variables, for at most `timeout`.
fn run_vp_postinstall(
    root: bool,
    primary_user: Option<&str>,
    post: &VpPostinstall,
    argv: &[String],
    timeout: Duration,
) -> Result<String, String> {
    let home = user_home(root, primary_user)?;
    let path = format!(
        "{}:{}",
        post.dir.join("node_modules/.bin").display(),
        user_path(home.as_deref())
    );
    let dir = post.dir.to_string_lossy();
    let env = [
        ("npm_lifecycle_event", "postinstall"),
        ("npm_package_name", post.package.as_str()),
        ("npm_package_version", post.version.as_str()),
        ("npm_config_global", "true"),
        ("INIT_CWD", dir.as_ref()),
    ];
    let (program, args) = argv.split_first().ok_or("empty postinstall command")?;
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let mut cmd = command_with_path(root, primary_user, &path, &env, program, &args)?;
    cmd.current_dir(&post.dir);
    run_output_timeout(cmd, timeout)
        .map_err(|e| format!("{} postinstall ({}) failed: {e}", post.package, post.script))
}

/// After `vp` installed or updated global `package`, runs its `postinstall` script, which `vp`
/// skipped. Returns `out` with the script's output appended.
fn finish_vp_install(
    primary_user: Option<&str>,
    package: &str,
    out: String,
) -> Result<String, String> {
    let root = is_root();
    let home = user_home(root, primary_user)?.ok_or("vp postinstall: no home folder")?;
    let packages = vp_packages_root(root, &home);
    let Some(post) = find_vp_postinstall(&packages, package).map_err(|e| {
        format!("vp installed {package}, but its postinstall could not be checked: {e}")
    })?
    else {
        return Ok(out);
    };
    let ran = run_vp_postinstall(
        root,
        primary_user,
        &post,
        &vp_postinstall_argv(&post),
        VP_POSTINSTALL_TIMEOUT,
    )?;
    Ok(if ran.trim().is_empty() {
        out
    } else {
        format!("{out}\n{ran}")
    })
}

/// [`run_output`] that sends `SIGTERM` after `timeout`, then kills the command after
/// [`TERMINATE_GRACE`].
fn run_output_timeout(mut cmd: Command, timeout: Duration) -> Result<String, String> {
    use std::io::Read;
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("spawn failed: {e}"))?;
    let drain = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_end(&mut bytes);
            }
            bytes
        })
    };
    let stdout = drain(
        child
            .stdout
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let stderr = drain(
        child
            .stderr
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() < timeout => {
                std::thread::sleep(Duration::from_millis(100))
            }
            Ok(None) => {
                if let Ok(pid) = i32::try_from(child.id()) {
                    // SAFETY: `kill` takes plain integers; `pid` is this command's own child.
                    unsafe { libc::kill(pid, libc::SIGTERM) };
                }
                let grace = Instant::now();
                while grace.elapsed() < TERMINATE_GRACE {
                    if matches!(child.try_wait(), Ok(Some(_))) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                let _ = child.kill();
                let _ = child.wait();
                // The pipes may stay open in a grandchild; their readers are left to end on their own.
                return Err(format!("timed out after {}s", timeout.as_secs()));
            }
            Err(e) => return Err(format!("wait failed: {e}")),
        }
    };
    let stdout = stdout.join().unwrap_or_default();
    let stderr = stderr.join().unwrap_or_default();
    if status.success() {
        return Ok(String::from_utf8_lossy(&stdout).into_owned());
    }
    let stderr = String::from_utf8_lossy(&stderr).trim().to_owned();
    let code = status
        .code()
        .map_or_else(|| "signal".into(), |c| c.to_string());
    if stderr.is_empty() {
        Err(format!("exited with status {code}"))
    } else {
        Err(format!("exited with status {code}: {stderr}"))
    }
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
                &["global", "update", package, "-W"],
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
            let out = run_output(user_command(
                primary_user,
                "vp",
                &["update", "-g", "--latest", package],
            )?)?;
            finish_vp_install(primary_user, package, out)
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
            let out = run_output(user_command(primary_user, "vp", &["add", "-g", package])?)?;
            finish_vp_install(primary_user, package, out)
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
    let out = run_output(user_command(primary_user, manager, &args)?)?;
    if manager == "vp" {
        return finish_vp_install(primary_user, package, out);
    }
    Ok(out)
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
                command_for_identity(true, name, &[], "mas", &["list"]).is_err(),
                "{name:?}"
            );
        }
        let account = resolve_unprivileged_user("daemon").unwrap();
        let command = command_for_identity(true, Some("daemon"), &[], "mas", &["list"]).unwrap();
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
            command_for_identity(false, None, &[], "mas", &["list"])
                .unwrap()
                .get_program(),
            "mas"
        );
    }

    /// A fake `vp` packages folder: `<root>/<package>.json` and its install folder.
    fn fake_vp_package(root: &Path, package: &str, scripts: serde_json::Value) -> PathBuf {
        let id = "#3a16a75e-58fc-4ee9-80a0-5a4ecf5e8c48";
        let record = root.join(format!("{package}.json"));
        std::fs::create_dir_all(record.parent().unwrap()).unwrap();
        std::fs::write(
            &record,
            serde_json::json!({"name": package, "version": "1.2.3", "installId": id,
                "platform": {"node": "24.22.1"}, "bins": ["tool"], "manager": "npm"})
            .to_string(),
        )
        .unwrap();
        let dir = root
            .join(format!("{package}{id}"))
            .join("lib/node_modules")
            .join(package);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("package.json"),
            serde_json::json!({"name": package, "version": "1.2.3", "scripts": scripts})
                .to_string(),
        )
        .unwrap();
        dir
    }

    #[test]
    fn finds_the_postinstall_of_scoped_and_unscoped_vp_packages() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for (package, script) in [
            ("@anthropic-ai/claude-code", "node install.cjs"),
            ("plain-tool", "node ./postinstall.mjs"),
        ] {
            let dir = fake_vp_package(root, package, serde_json::json!({"postinstall": script}));
            let post = find_vp_postinstall(root, package).unwrap().unwrap();
            assert_eq!(post.package, package);
            assert_eq!(post.version, "1.2.3");
            assert_eq!(post.script, script);
            assert_eq!(post.node.as_deref(), Some("24.22.1"));
            assert_eq!(post.dir, dir.canonicalize().unwrap());
            assert_eq!(
                vp_postinstall_argv(&post),
                [
                    "vp", "env", "exec", "--node", "24.22.1", "/bin/sh", "-c", script
                ]
            );
        }
    }

    #[test]
    fn a_vp_package_without_postinstall_needs_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        fake_vp_package(tmp.path(), "quiet", serde_json::json!({"build": "tsc"}));
        assert_eq!(find_vp_postinstall(tmp.path(), "quiet").unwrap(), None);
        fake_vp_package(
            tmp.path(),
            "@s/blank",
            serde_json::json!({"postinstall": "  "}),
        );
        assert_eq!(find_vp_postinstall(tmp.path(), "@s/blank").unwrap(), None);
        // A package vp does not know is an error, never a silent success.
        assert!(find_vp_postinstall(tmp.path(), "missing").is_err());
    }

    #[test]
    fn a_vp_postinstall_runs_in_the_package_folder_and_its_failure_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = fake_vp_package(
            tmp.path(),
            "@scope/ok",
            serde_json::json!({"postinstall": "echo \"$npm_lifecycle_event $npm_package_name\" > ran.txt; echo done"}),
        );
        let post = find_vp_postinstall(tmp.path(), "@scope/ok")
            .unwrap()
            .unwrap();
        let sh =
            |post: &VpPostinstall| vec!["/bin/sh".to_owned(), "-c".into(), post.script.clone()];
        let out =
            run_vp_postinstall(false, None, &post, &sh(&post), Duration::from_secs(30)).unwrap();
        assert_eq!(out.trim(), "done");
        assert_eq!(
            std::fs::read_to_string(dir.join("ran.txt")).unwrap().trim(),
            "postinstall @scope/ok"
        );

        fake_vp_package(
            tmp.path(),
            "broken",
            serde_json::json!({"postinstall": "echo boom >&2; exit 3"}),
        );
        let post = find_vp_postinstall(tmp.path(), "broken").unwrap().unwrap();
        let err = run_vp_postinstall(false, None, &post, &sh(&post), Duration::from_secs(30))
            .unwrap_err();
        assert!(err.contains("broken postinstall"), "{err}");
        assert!(err.contains("status 3: boom"), "{err}");

        fake_vp_package(
            tmp.path(),
            "slow",
            serde_json::json!({"postinstall": "sleep 30"}),
        );
        let post = find_vp_postinstall(tmp.path(), "slow").unwrap().unwrap();
        let started = Instant::now();
        let err = run_vp_postinstall(false, None, &post, &sh(&post), Duration::from_millis(300))
            .unwrap_err();
        assert!(err.contains("timed out"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(15));
    }

    #[test]
    fn a_vp_package_folder_outside_its_node_modules_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("packages");
        std::fs::create_dir_all(&root).unwrap();
        assert!(find_vp_postinstall(&root, "../evil").is_err());
        assert!(find_vp_postinstall(&root, "@scope/../../evil").is_err());

        // The package folder is a symlink out of node_modules.
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(
            outside.join("package.json"),
            r#"{"name":"escape","scripts":{"postinstall":"touch pwned"}}"#,
        )
        .unwrap();
        let dir = fake_vp_package(&root, "escape", serde_json::json!({}));
        std::fs::remove_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink(&outside, &dir).unwrap();
        let err = find_vp_postinstall(&root, "escape").unwrap_err();
        assert!(err.contains("outside"), "{err}");

        // The install id in the record walks out of the packages folder.
        let id_escape = root.join("idesc.json");
        std::fs::write(&id_escape, r##"{"installId":"#/../../outside"}"##).unwrap();
        assert!(
            find_vp_postinstall(&root, "idesc")
                .unwrap_err()
                .contains("install id")
        );

        // The manifest names another package.
        let dir = fake_vp_package(&root, "liar", serde_json::json!({"postinstall": "true"}));
        std::fs::write(
            dir.join("package.json"),
            r#"{"name":"other","scripts":{"postinstall":"true"}}"#,
        )
        .unwrap();
        assert!(
            find_vp_postinstall(&root, "liar")
                .unwrap_err()
                .contains("not liar")
        );
    }

    #[test]
    fn brew_tokens_are_formula_or_tap_names_only() {
        for ok in [
            "git",
            "python@3.12",
            "node_exporter",
            "hashicorp/tap/terraform",
            "homebrew/cask/ghostty",
            "a",
        ] {
            assert!(valid_brew_token(ok), "{ok}");
        }
        for bad in [
            "",
            "/tmp/evil.rb",
            "./foo.rb",
            "../foo",
            "foo.rb",
            "Foo.RB",
            "user/tap/evil.rb",
            "http://example.com/evil.rb",
            "https://example.com/x",
            "-v",
            "--force",
            "a/b",
            "a/b/c/d",
            "user//name",
            "user/tap/",
            "a..b",
            ".hidden",
            "a b",
            "a;b",
            &"a".repeat(129),
        ] {
            assert!(!valid_brew_token(bad), "{bad:?}");
        }
    }

    #[test]
    fn read_only_brew_commands_never_update_homebrew() {
        let has = |cmd: &Command, key: &str| {
            cmd.get_envs()
                .any(|(k, v)| k == key && v.is_some_and(|v| v == "1"))
        };
        let cmd = command_for_identity(false, None, &BREW_READ_ENV, "brew", &["outdated"]).unwrap();
        assert!(has(&cmd, "HOMEBREW_NO_AUTO_UPDATE"));
        assert!(has(&cmd, "HOMEBREW_NO_ENV_HINTS"));
        if !is_root() {
            let cmd = brew_read_command(None, &["info", "--installed", "--json=v2"]).unwrap();
            assert!(has(&cmd, "HOMEBREW_NO_AUTO_UPDATE"));
        }

        // As root, sudo resets the environment, so the variables go through `env`.
        let cmd =
            command_for_identity(true, Some("daemon"), &BREW_READ_ENV, "brew", &["list"]).unwrap();
        let args: Vec<_> = cmd.get_args().map(|a| a.to_str().unwrap()).collect();
        let program = args.iter().position(|a| *a == "brew").unwrap();
        assert!(args[..program].contains(&"HOMEBREW_NO_AUTO_UPDATE=1"));
        assert!(args[..program].contains(&"HOMEBREW_NO_ENV_HINTS=1"));
        assert_eq!(&args[program..], ["brew", "list"]);

        // A mutating command keeps Homebrew's own behavior.
        let cmd = command_for_identity(false, None, &[], "brew", &["upgrade"]).unwrap();
        assert!(!has(&cmd, "HOMEBREW_NO_AUTO_UPDATE"));
    }

    #[test]
    fn uv_names_match_in_pep503_form() {
        assert_eq!(normalize_pep503("PyYAML"), "pyyaml");
        assert_eq!(normalize_pep503("Foo__Bar.-baz"), "foo-bar-baz");
        assert_eq!(normalize_pep503("ansible_core"), "ansible-core");

        let outdated = r#"[{"name":"ansible-core","version":"2.20.0","latest_version":"2.22.0"},
            {"name":"pyyaml","version":"6.0","latest_version":"6.1"}]"#;
        assert_eq!(
            parse_uv_outdated_latest("Ansible_Core", outdated).as_deref(),
            Some("2.22.0")
        );
        assert_eq!(
            parse_uv_outdated_latest("PyYAML", outdated).as_deref(),
            Some("6.1")
        );
        assert_eq!(parse_uv_outdated_latest("ruff", outdated), None);

        let entries = vec![
            UvToolEntry {
                name: "Ansible_Core".into(),
                version: "2.20.0".into(),
                venv_path: None,
            },
            UvToolEntry {
                name: "ruff".into(),
                version: "0.17.0".into(),
                venv_path: None,
            },
        ];
        let latest = BTreeMap::from([(normalize_pep503("ansible-core"), "2.22.0".to_owned())]);
        let items = build_uv_tools(entries, &latest);
        assert_eq!(items[0].name, "Ansible_Core");
        assert!(items[0].outdated);
        assert_eq!(items[0].latest, "2.22.0");
        assert!(!items[1].outdated);

        assert!(same_package("uv", "Ansible_Core", "ansible-core"));
        assert!(!same_package("npm", "Foo", "foo"));
        let managed = [orbit_proto::managed::Tool {
            id: 1,
            manager: "uv".into(),
            package: "ansible-core".into(),
            display_name: None,
            pinned: false,
        }];
        assert_eq!(filter_managed_tools(items.clone(), &managed).len(), 1);
        assert_eq!(
            resolve_managed_upgrades(&["uv:Ansible_Core".into()], &items, &managed).unwrap(),
            [("uv".to_owned(), "ansible-core".to_owned())]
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
