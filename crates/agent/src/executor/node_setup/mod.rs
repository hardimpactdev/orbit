//! `node.setup`: the node's setup after node:add's SSH step. The Gateway sends it once the agent's
//! first heartbeat arrived. Each step is idempotent.
//!
//! Ported from Orbit's `apps/agent/src/commands/node_bootstrap.rs` and `os_release.rs`
//! (`feat/gateway-rust-migration`), combined with Omega's root SSH hardening:
//!
//! 1. Validate request parameters (`login_user`, `public_key`, `harden_ssh`, optional `releases`,
//!    `packages`, `dns_policy`, `fleet_root_ca`).
//! 2. Verify `/etc/os-release` names Ubuntu on a supported codename (`resolute` by default) without
//!    executing shell content.
//! 3. Pre-flight account and sudoers path safety checks (refusing symlinks or unsafe paths before
//!    touching packages or DNS).
//! 4. Install Orbit's base packages (`ca-certificates`, `curl`, `gnupg`, `libnss-resolve`,
//!    `openssh-client`, `sudo`, `wireguard`) under the role lock and WireGuard peer lock,
//!    narrowly suspending and unconditionally restoring owned route-all DNS when package sources
//!    do not resolve. Install the Fleet Root CA in the host trust store when provided.
//! 5. Ensure the login user's `.ssh`, `.orbit`, `authorized_keys`, and prefixed sudoers rule
//!    (`/etc/sudoers.d/<prefix>-<user>`, validated by `visudo -cf`), preserving existing directory
//!    modes and verifying sshd `StrictModes`.
//! 6. With `harden_ssh`, close root SSH login with `/etc/ssh/sshd_config.d/01-<prefix>.conf`
//!    (`PermitRootLogin no`) under `sshd.lock`, rolling back on validation or reload failure.

mod account;
pub(crate) mod fleet_root_ca;
pub(crate) mod os_release;
mod packages;
mod sshd;

use std::{
    fmt, fs,
    io::{self, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Command,
    sync::LazyLock,
    time::Duration,
};

use regex::Regex;
use serde_json::{Value, json};

use super::Context;
use fleet_root_ca::FleetRootCa;

/// Orbit's base apt packages (`NodeBootstrapPackageCatalog::forNode`, without `ufw`: Orbit enforces firewall
/// policy directly via netlink nftables in `orbit-firewall`).
pub const BASE_PACKAGES: &[&str] = &[
    "ca-certificates",
    "curl",
    "gnupg",
    "libnss-resolve",
    "openssh-client",
    "sudo",
    "wireguard",
];

/// Supported Ubuntu release codenames (`UbuntuRelease::supportedCodenames`).
pub const DEFAULT_RELEASES: &[&str] = &["resolute"];

const MAX_PUBLIC_KEY_LEN: usize = 16384;
const PEER_LOCK_WAIT: Duration = Duration::from_secs(30);

/// How `node.setup` handles an existing Orbit route-all WireGuard DNS link when apt cannot resolve.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DnsPolicy {
    Managed,
    Preserve,
}

/// Structured errors carrying Orbit's `node.bootstrap_*` error codes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SetupError {
    Invalid(String),
    Unsupported { id: String, codename: String },
    Unsafe { path: String },
    Dns { reason: String },
    Failed { stage: String, detail: String },
    Recovery,
}

impl SetupError {
    pub fn failed(stage: impl Into<String>, detail: impl Into<String>) -> Self {
        Self::Failed {
            stage: stage.into(),
            detail: detail.into(),
        }
    }

    pub fn dns(reason: impl Into<String>) -> Self {
        Self::Dns {
            reason: reason.into(),
        }
    }

    pub fn unsafe_path(path: &Path) -> Self {
        Self::Unsafe {
            path: path.display().to_string(),
        }
    }
}

impl fmt::Display for SetupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(msg) => write!(f, "node.bootstrap_invalid: {msg}"),
            Self::Unsupported { id, codename } => write!(
                f,
                "node.bootstrap_os_unsupported: Node operating system [{id}/{codename}] is not supported."
            ),
            Self::Unsafe { path } => write!(
                f,
                "node.bootstrap_unsafe: {path} is not a real directory or regular file"
            ),
            Self::Dns { reason } => write!(f, "node.bootstrap_dns_refused: {reason}"),
            Self::Failed { stage, detail } => {
                write!(f, "node.bootstrap_failed: {stage}: {detail}")
            }
            Self::Recovery => write!(
                f,
                "node.bootstrap_dns_recovery_failed: Could not restore Orbit bootstrap DNS."
            ),
        }
    }
}

impl std::error::Error for SetupError {}

/// Rooted filesystem handle so tests run inside a temporary directory without touching the host.
#[derive(Debug, Clone)]
pub struct Files {
    pub root: PathBuf,
    pub uid: u32,
    pub gid: u32,
}

impl Files {
    pub fn system() -> Self {
        Self {
            root: PathBuf::from("/"),
            uid: 0,
            gid: 0,
        }
    }

    /// Maps an absolute system path (such as `/etc/os-release`) under `self.root`.
    pub fn path(&self, absolute: &str) -> PathBuf {
        self.root.join(absolute.trim_start_matches('/'))
    }

    /// Atomically publishes `content` to `dest` via an `O_NOFOLLOW` temp file, `fchown`,
    /// `set_permissions`, `sync_all`, and `rename`.
    pub fn publish(
        &self,
        dest: &Path,
        content: &[u8],
        mode: u32,
        uid: u32,
        gid: u32,
    ) -> io::Result<()> {
        let name = dest
            .file_name()
            .ok_or_else(|| io::Error::other("destination has no file name"))?;
        let candidate = dest.with_file_name(format!(
            ".{}.orbit-{}.tmp",
            name.to_string_lossy(),
            std::process::id()
        ));
        let _ = fs::remove_file(&candidate);
        let written = (|| {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(mode)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&candidate)?;
            file.write_all(content)?;
            rustix::fs::fchown(
                &file,
                Some(rustix::fs::Uid::from_raw(uid)),
                Some(rustix::fs::Gid::from_raw(gid)),
            )?;
            file.set_permissions(fs::Permissions::from_mode(mode))?;
            file.sync_all()?;
            fs::rename(&candidate, dest)
        })();
        if written.is_err() {
            let _ = fs::remove_file(&candidate);
        }
        written
    }
}

/// One external command with its timeout.
#[derive(Debug, Clone)]
pub struct Invocation {
    pub argv: Vec<String>,
    pub timeout_secs: u64,
}

impl Invocation {
    pub fn new(argv: &[&str], timeout_secs: u64) -> Self {
        Self {
            argv: argv.iter().map(|s| (*s).to_owned()).collect(),
            timeout_secs,
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct CommandOutput {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Whether a non-zero exit code fails the stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequireSuccess {
    Yes,
    No,
}

/// External command execution, abstracted for unit tests.
pub trait Host {
    fn execute(&mut self, call: &Invocation) -> Result<CommandOutput, String>;
}

/// Executes commands on the host under `/usr/bin/timeout` with non-interactive C locale.
pub struct SystemHost;

impl Host for SystemHost {
    fn execute(&mut self, call: &Invocation) -> Result<CommandOutput, String> {
        let Some((program, args)) = call.argv.split_first() else {
            return Err("empty command".into());
        };
        let out = Command::new("/usr/bin/timeout")
            .arg("--kill-after=5s")
            .arg(format!("{}s", call.timeout_secs))
            .arg(program)
            .args(args)
            .env("LC_ALL", "C")
            .env("DEBIAN_FRONTEND", "noninteractive")
            .env("NEEDRESTART_MODE", "l")
            .output()
            .map_err(|e| format!("{program}: {e}"))?;
        Ok(CommandOutput {
            code: out.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }
}

pub fn run(
    host: &mut impl Host,
    argv: &[&str],
    timeout_secs: u64,
    stage: &str,
    require: RequireSuccess,
) -> Result<CommandOutput, SetupError> {
    let out = host
        .execute(&Invocation::new(argv, timeout_secs))
        .map_err(|detail| SetupError::failed(stage, detail))?;
    if require == RequireSuccess::Yes && out.code != 0 {
        let tail = orbit_redact::redact_tail(&out.stderr, 5);
        let detail = if tail.is_empty() {
            format!("exited with status {}", out.code)
        } else {
            format!("exited with status {}: {tail}", out.code)
        };
        return Err(SetupError::failed(stage, detail));
    }
    Ok(out)
}

/// Validated `node.setup` request parameters.
#[derive(Debug, Clone)]
pub struct Input {
    pub login_user: String,
    pub public_key: String,
    pub key_fields: (String, String),
    pub harden_ssh: bool,
    pub releases: Vec<String>,
    pub packages: Vec<String>,
    pub dns_policy: DnsPolicy,
    fleet_root_ca: Option<FleetRootCa>,
}

fn valid_package_token(token: &str) -> bool {
    static TOKEN: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\A[a-z0-9][a-z0-9+.-]*\z").expect("literal pattern"));
    TOKEN.is_match(token)
}

fn parse_string_list(params: &Value, name: &str, defaults: &[&str]) -> Result<Vec<String>, String> {
    match &params[name] {
        Value::Null => Ok(defaults.iter().map(|s| (*s).to_owned()).collect()),
        Value::Array(items) if !items.is_empty() => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let token = item
                    .as_str()
                    .filter(|s| valid_package_token(s))
                    .ok_or_else(|| {
                        SetupError::Invalid(format!("params.{name} contains an invalid entry"))
                            .to_string()
                    })?;
                out.push(token.to_owned());
            }
            Ok(out)
        }
        _ => Err(
            SetupError::Invalid(format!("params.{name} must be a non-empty list of names"))
                .to_string(),
        ),
    }
}

impl Input {
    pub fn from_params(params: &Value) -> Result<Self, String> {
        let login_user = params["login_user"]
            .as_str()
            .ok_or_else(|| "params.login_user is required".to_string())?;
        let public_key = params["public_key"]
            .as_str()
            .ok_or_else(|| "params.public_key is required".to_string())?;
        let harden_ssh = params["harden_ssh"]
            .as_bool()
            .ok_or_else(|| "params.harden_ssh must be a boolean".to_string())?;
        if !orbit_proto::is_login_user(login_user) {
            return Err("params.login_user must be a user name other than root".into());
        }
        if public_key.len() > MAX_PUBLIC_KEY_LEN || public_key.chars().any(char::is_control) {
            return Err(SetupError::Invalid(
                "params.public_key must be a single line of at most 16384 bytes".into(),
            )
            .to_string());
        }
        let key_fields = account::key_fields(public_key)
            .ok_or_else(|| "params.public_key must be one SSH public key".to_string())?;
        let releases = parse_string_list(params, "releases", DEFAULT_RELEASES)?;
        let packages = parse_string_list(params, "packages", BASE_PACKAGES)?;
        let dns_policy = match &params["dns_policy"] {
            Value::Null => DnsPolicy::Managed,
            Value::String(s) if s == "managed" => DnsPolicy::Managed,
            Value::String(s) if s == "preserve" => DnsPolicy::Preserve,
            _ => {
                return Err(SetupError::Invalid(
                    "params.dns_policy must be 'managed' or 'preserve'".into(),
                )
                .to_string());
            }
        };
        let fleet_root_ca = match &params["fleet_root_ca"] {
            Value::Null => None,
            Value::String(pem) => Some(FleetRootCa::parse(pem).map_err(|e| e.to_string())?),
            _ => return Err("params.fleet_root_ca must be a PEM string".into()),
        };
        Ok(Self {
            login_user: login_user.to_owned(),
            public_key: public_key.to_owned(),
            key_fields,
            harden_ssh,
            releases,
            packages,
            dns_policy,
            fleet_root_ca,
        })
    }
}

/// Node paths and locks used by [`run_setup`].
#[derive(Debug, Clone)]
pub struct SetupConfig {
    pub prefix: String,
    pub wireguard_interface: String,
    pub state_dir: PathBuf,
    pub roles_lock: Option<PathBuf>,
    pub sshd_owner: sshd::Owner,
    pub peer_lock_wait: Duration,
}

/// Executes the full `node.setup` sequence against `files`, `host`, `recovery`, and `sshd`.
pub fn run_setup(
    files: &Files,
    host: &mut impl Host,
    recovery: &mut impl Host,
    sshd_ctl: &dyn sshd::Sshd,
    cfg: &SetupConfig,
    input: &Input,
) -> Result<Value, SetupError> {
    // 1. OS check before any command or host mutation.
    let os = os_release::check_platform(files, &input.releases)?;

    // 2. Pre-flight account and sudoers path safety checks before touching packages or DNS.
    let prior = account::Account::lookup(host, &input.login_user)?;
    if let Some(existing) = &prior {
        account::check_account(existing)?;
    }
    account::check_sudo_paths(
        files,
        &cfg.prefix,
        &input.login_user,
        account::Presence::Optional,
    )?;

    if let Some(ca) = &input.fleet_root_ca {
        ca.preflight(files, &cfg.prefix)?;
    }

    // 3. Base packages + narrowly suspended owned DNS (under role lock + WireGuard peer lock).
    let pkg_outcome = {
        let _role_lock = match &cfg.roles_lock {
            Some(lock_path) => {
                if let Some(parent) = lock_path.parent() {
                    fs::create_dir_all(parent).map_err(|e| {
                        SetupError::failed("role-lock", format!("{}: {e}", parent.display()))
                    })?;
                }
                let lock_str = lock_path.to_string_lossy();
                Some(
                    orbit_host::lock_exclusive(
                        &orbit_host::NodeSystem::new(),
                        &lock_str,
                        orbit_host::LOCK_WAIT,
                    )
                    .map_err(|f| {
                        SetupError::failed("role-lock", format!("{}: {}", f.code, f.detail))
                    })?,
                )
            }
            None => None,
        };
        let outcome = packages::install_base_packages(
            files,
            host,
            recovery,
            &cfg.wireguard_interface,
            &input.packages,
            input.dns_policy,
            cfg.peer_lock_wait,
        )?;
        if let Some(ca) = &input.fleet_root_ca {
            ca.install(files, host, &cfg.prefix)?;
        }
        outcome
    };

    // 4. Managed SSH account, `.orbit`, `authorized_keys`, sudoers rule, and StrictModes check.
    account::prepare_and_verify(
        files,
        host,
        &cfg.prefix,
        &input.login_user,
        &input.public_key,
        &input.key_fields,
        prior,
    )?;

    // 5. Optional root SSH login hardening under `sshd.lock`.
    let root_login = if input.harden_ssh {
        fs::create_dir_all(&cfg.state_dir).map_err(|e| {
            SetupError::failed("sshd-lock", format!("{}: {e}", cfg.state_dir.display()))
        })?;
        let lock_path = cfg.state_dir.join("sshd.lock");
        let lock_str = lock_path.to_string_lossy();
        let _sshd_lock = orbit_host::lock_exclusive(
            &orbit_host::NodeSystem::new(),
            &lock_str,
            orbit_host::LOCK_WAIT,
        )
        .map_err(|f| SetupError::failed("sshd-lock", format!("{}: {}", f.code, f.detail)))?;
        let dest = files.path(&format!("/etc/ssh/sshd_config.d/01-{}.conf", cfg.prefix));
        let changed = sshd::close_root_login(sshd_ctl, &dest, cfg.sshd_owner, &input.login_user)
            .map_err(|e| SetupError::failed("sshd-harden", e))?;
        json!({"state": "closed", "sshd_drop_in": dest, "changed": changed})
    } else {
        json!({"state": "unchanged"})
    };

    Ok(json!({
        "os": {"id": os.id, "codename": os.codename},
        "packages": input.packages,
        "dns_suspended": pkg_outcome.dns_suspended,
        "login_user": input.login_user,
        "root_login": root_login,
    }))
}

pub fn node_setup(ctx: &Context, params: &Value) -> Result<Value, String> {
    let input = Input::from_params(params)?;
    let state_dir = PathBuf::from(&ctx.roles.state);
    let cfg = SetupConfig {
        prefix: ctx.roles.prefix.clone(),
        wireguard_interface: ctx.roles.wireguard_interface().to_owned(),
        roles_lock: Some(state_dir.join("roles.lock")),
        state_dir,
        sshd_owner: sshd::Owner::ROOT,
        peer_lock_wait: PEER_LOCK_WAIT,
    };
    run_setup(
        &Files::system(),
        &mut SystemHost,
        &mut SystemHost,
        &sshd::SystemSshd,
        &cfg,
        &input,
    )
    .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests;
