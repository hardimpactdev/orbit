//! Claude Code, Codex, Antigravity (`agy`) and Grok Unified CLIs, each installed from its pinned artifact into
//! `<root>/<cli>/<version>`.
//!
//! - Claude Code comes from npm's Linux x64 (glibc) platform package, whose one executable is `package/claude`; no npm
//!   runs. Its folder holds `claude` alone, and a folder that exists is complete.
//! - Codex is its whole package: `bin/codex` with the helpers it runs beside it (`bin/codex-code-mode-host`,
//!   `codex-path/rg`, `codex-resources/bwrap`) and `codex-package.json`. A folder that holds `codex-package.json` is
//!   complete; one without it holds an earlier install of the bare binary alone, which the package replaces in one
//!   exchange (a Codex still running from it keeps its open binary).
//! - Antigravity (`agy`) comes from Google's Linux x64 release tarball, whose one executable is `antigravity`, exposed
//!   as `agy`. Its folder holds `agy` alone, and a folder that exists is complete.
//! - Grok Unified comes from xAI's standalone Linux x86_64 executable, installed as `grok`. Its folder holds `grok`
//!   alone, and a folder that exists is complete.
//!
//! Each stages under a sibling staging name, runs once with a scratch home to prove its version, and is renamed into
//! place last ([`super::stage`]), so a failure leaves the live install as it was.

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::time::Duration;

use orbit_agent_tools::tarball::{self, Symlinks};
use orbit_command::BoundedCommand;

use super::stage::{self, Existing, Staged};

/// How long a version check may run.
const VERSION_CHECK_LIMIT: Duration = Duration::from_secs(120);
/// The `PATH` a version check runs with: system folders only, never the runtime's own.
const CHECK_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// One agent CLI the runtime folder serves to every Instance's Conn Server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentCli {
    Claude,
    Codex,
    Agy,
    Grok,
}

impl AgentCli {
    /// The tool folder under the runtime root, and the name steps describe it by.
    pub fn folder(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Agy => "agy",
            Self::Grok => "grok",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Claude => "Claude Code",
            Self::Codex => "Codex",
            Self::Agy => "Antigravity",
            Self::Grok => "Grok",
        }
    }
}

/// Unpacks or copies `cli` `version` from `archive` at `<root>/<cli>/<version>`. Returns whether it changed anything.
///
/// # Errors
///
/// Fails, leaving the live install as it was, when the download does not unpack safely, lacks a required file, does not
/// run or reports another version, or the folder cannot be published.
pub(in crate::executor::roles) fn install(
    cli: AgentCli,
    root: &Path,
    version: &str,
    archive: &Path,
) -> Result<bool, String> {
    let label = cli.label();
    if !stage::plain_name(version) {
        return Err(format!("{label} version {version:?} is no folder name"));
    }
    let dir = root.join(cli.folder()).join(version);
    let complete = match cli {
        AgentCli::Claude | AgentCli::Agy | AgentCli::Grok => dir.clone(),
        AgentCli::Codex => dir.join("codex-package.json"),
    };
    if fs::symlink_metadata(&complete).is_ok_and(|meta| match cli {
        AgentCli::Claude | AgentCli::Agy | AgentCli::Grok => meta.is_dir(),
        AgentCli::Codex => meta.is_file(),
    }) {
        return Ok(false);
    }
    let io = |what: &str, error: std::io::Error| format!("{label} {version}: {what}: {error}");
    let stage = Staged::new(&dir).map_err(|e| io("stage", e))?;
    match cli {
        AgentCli::Claude => {
            let unpack = stage.path().join(".unpack");
            fs::create_dir(&unpack).map_err(|e| io("stage", e))?;
            tarball::unpack_tree(archive, &unpack, Symlinks::Reject)
                .map_err(|e| format!("the {label} {version} archive does not unpack: {e}"))?;
            let binary = unpack.join("package/claude");
            if !fs::symlink_metadata(&binary).is_ok_and(|meta| meta.is_file()) {
                return Err(format!(
                    "the {label} {version} archive has no package/claude"
                ));
            }
            let claude = stage.path().join("claude");
            fs::rename(&binary, &claude).map_err(|e| io("install", e))?;
            fs::set_permissions(&claude, fs::Permissions::from_mode(0o755))
                .map_err(|e| io("install", e))?;
            fs::remove_dir_all(&unpack).map_err(|e| io("install", e))?;
        }
        AgentCli::Codex => {
            tarball::unpack_tree(archive, stage.path(), Symlinks::AllowInRoot)
                .map_err(|e| format!("the {label} {version} package does not unpack: {e}"))?;
            for (part, executable) in [
                ("codex-package.json", false),
                ("bin/codex", true),
                ("bin/codex-code-mode-host", true),
            ] {
                let usable = fs::symlink_metadata(stage.path().join(part)).is_ok_and(|meta| {
                    meta.is_file() && (!executable || meta.permissions().mode() & 0o111 != 0)
                });
                if !usable {
                    return Err(format!("the {label} {version} package has no {part}"));
                }
            }
        }
        AgentCli::Agy => {
            let unpack = stage.path().join(".unpack");
            fs::create_dir(&unpack).map_err(|e| io("stage", e))?;
            tarball::unpack_tree(archive, &unpack, Symlinks::Reject)
                .map_err(|e| format!("the {label} {version} archive does not unpack: {e}"))?;
            let binary = unpack.join("antigravity");
            if !fs::symlink_metadata(&binary).is_ok_and(|meta| meta.is_file()) {
                return Err(format!("the {label} {version} archive has no antigravity"));
            }
            let agy = stage.path().join("agy");
            fs::rename(&binary, &agy).map_err(|e| io("install", e))?;
            fs::set_permissions(&agy, fs::Permissions::from_mode(0o755))
                .map_err(|e| io("install", e))?;
            fs::remove_dir_all(&unpack).map_err(|e| io("install", e))?;
        }
        AgentCli::Grok => {
            if !fs::symlink_metadata(archive).is_ok_and(|meta| meta.is_file()) {
                return Err(format!(
                    "the {label} {version} download is not a regular file"
                ));
            }
            let grok = stage.path().join("grok");
            fs::copy(archive, &grok).map_err(|e| io("install", e))?;
            fs::set_permissions(&grok, fs::Permissions::from_mode(0o755))
                .map_err(|e| io("install", e))?;
        }
    }
    prove_version(cli, stage.path(), version)?;
    stage::seal(stage.path()).map_err(|e| io("set ownership and modes", e))?;
    let existing = match cli {
        AgentCli::Claude | AgentCli::Agy | AgentCli::Grok => Existing::Keep,
        AgentCli::Codex => Existing::Replace,
    };
    stage.publish(existing).map_err(|e| io("publish", e))?;
    Ok(true)
}

/// Runs the staged executable's `--version` with a scratch home and configuration folder, so the check writes nothing
/// into the release or any user's home, and compares what it prints with the pinned version.
fn prove_version(cli: AgentCli, staged: &Path, version: &str) -> Result<(), String> {
    let label = cli.label();
    let scratch = tempfile::Builder::new()
        .prefix("orbit-agent-cli-check-")
        .tempdir()
        .map_err(|e| format!("{label} {version}: scratch home: {e}"))?;
    let home = scratch.path();
    let program = match cli {
        AgentCli::Claude => staged.join("claude"),
        AgentCli::Codex => staged.join("bin/codex"),
        AgentCli::Agy => staged.join("agy"),
        AgentCli::Grok => staged.join("grok"),
    };
    let output = super::tools::run_unpacked(|| {
        let mut command = BoundedCommand::new(&program, VERSION_CHECK_LIMIT);
        command
            .arg("--version")
            .env_clear()
            .env("PATH", CHECK_PATH)
            .env("HOME", home)
            .discard_stderr();
        match cli {
            AgentCli::Claude => {
                command
                    .env("CLAUDE_CONFIG_DIR", home)
                    .env("DISABLE_AUTOUPDATER", "1");
            }
            AgentCli::Codex => {
                command.env("CODEX_HOME", home);
            }
            AgentCli::Agy => {
                command
                    .env("GEMINI_HOME", home)
                    .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true");
            }
            AgentCli::Grok => {
                command
                    .env("GROK_HOME", home)
                    .env("GROK_DISABLE_AUTOUPDATER", "1");
            }
        }
        command
    })
    .map_err(|_| format!("{label} {version} does not run"))?;
    if !output.success() {
        return Err(format!("{label} {version} does not run"));
    }
    let stdout = output.stdout_lossy();
    let got = stdout.trim_end_matches('\n');
    let matches = match cli {
        AgentCli::Claude => got == format!("{version} (Claude Code)"),
        AgentCli::Codex => got == format!("codex-cli {version}"),
        AgentCli::Agy => got == version,
        AgentCli::Grok => got
            .strip_prefix(&format!("grok {version}"))
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(' ')),
    };
    if !matches {
        return Err(format!("the {label} {version} archive holds {got}"));
    }
    Ok(())
}
