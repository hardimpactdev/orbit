//! The guest side of a task Instance on a Mac: the Conn relay's view of the clone's Conn Server, and the task orders'
//! commands through `vmpal exec` and files through `vmpal cp`.
//!
//! The Hub never connects to a guest. The agent reaches the server at `127.0.0.1:<host_port>`, the port VMPal
//! forwards to the guest's 3773, and runs the server's CLI and reads turn receipts inside the guest with `vmpal exec`.
//! Callers the Hub granted a held session reach the same server through the Instance's private route
//! ([`super::route`]); `conn.session_revoke` revokes those sessions here, as on Linux.
//!
//! # Guest template contract
//!
//! A `vm_template` is a shut-down macOS VM whose guest account (the one `vmpal exec` runs as) provides:
//!
//! - `/srv/workspace`, writable by the guest account (the template maps `/srv` through `/etc/synthetic.conf`). It may
//!   be absent or empty; `instance.create` makes it and checks the repository out there.
//! - The signed Conn Server bundle in `~/Applications` with executable [`GUEST_CONN_USER_BINARY`]. At create time
//!   the clone follows the host's released bundle. A missing user bundle fails creation, and a
//!   task's wake matches it again. The per-user LaunchAgent [`GUEST_CONN_LAUNCH_AGENT`], or
//!   [`GUEST_CONN_LEGACY_LAUNCH_AGENT`] in an older template, runs that executable on `127.0.0.1:3773` with state in [`GUEST_CONN_STATE`]. A `<label>-reload` job beside it may watch `model.env`.
//!   The job reads `~/.config/orbit/model.env` when it starts. Creation restarts it on fresh state. The state
//!   folder's parent, `/opt/conn-server`, is owned by the guest account: the restart removes and recreates the state
//!   folder (`0700`) without administrator rights, so every clone gets its own environment id and signing keys.
//! - Node.js 22.3 or later on the job's `PATH`, which Conn Server needs.
//! - The Command Line Tools provide `/usr/bin/git` and `/usr/bin/python3` (for the listener's `proc_pidpath` check).
//!   The guest also needs `curl`, `bash`, `launchctl`, `ditto`, `codesign`, `shasum` and `lsof`.
//! - No Git identity: `instance.create` sets `user.name` and `user.email` in the checkout's own Git configuration,
//!   so the task agent's commits work. The host's Git calls in the guest use none of it.
//! - Codex and the other model clients read `~/.codex/config.toml` and `~/.config/orbit/model.env`, which
//!   `instance.create` writes; the template carries neither. `model.env` also names the host's Orbit-services door
//!   (`ORBIT_SERVICES_URL`), opens Conn Server's QUIC listener on UDP 3773 to the host bridge alone (`CONN_QUIC_HOST`,
//!   `CONN_QUIC_ALLOW_PEER`) and, when the order names the Instance's Project, the Instance facts file
//!   `~/.config/orbit/instance` by its absolute path (`ORBIT_INSTANCE_FILE`).
//!
//! These names are pinned here so the host and the template agree in one place.
//!
//! The decisions are plain code over the [`Host`] trait and run in Linux tests with a fake host.

use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::Path;
use std::time::{Duration, Instant};

use orbit_agent::conn_guest::{self, Guest, RevokeParams};
use orbit_agent::conn_relay::{MAX_RECEIPT_BYTES, file_id};
use orbit_git::HardenedGit;
use orbit_proto::conn::ReceiptFile;
use orbit_proto::instance::AgentHomeFile;
use uuid::Uuid;
use zeroize::Zeroizing;

use serde_json::Value;

use super::cli::VmpalCommand;
use super::lifecycle::{CmdOutput, Host, describe, sync_home_files};
use super::names::clone_name;
use super::parse::parse_list;
use super::ports::Ports;

/// The server of the signed released bundle in the guest account's own `~/Applications`, relative to its home. The
/// CLI runs the first of this, [`GUEST_CONN_SYSTEM_BINARY`] and [`GUEST_CONN_LEGACY_BINARY`] that is an executable
/// file.
pub(crate) const GUEST_CONN_USER_BINARY: &str =
    "Applications/Conn Server.app/Contents/MacOS/conn-server";
/// The server of the signed released bundle installed for every account.
pub(crate) const GUEST_CONN_SYSTEM_BINARY: &str =
    "/Applications/Conn Server.app/Contents/MacOS/conn-server";
/// The server a template from before the released bundle carries.
pub(crate) const GUEST_CONN_LEGACY_BINARY: &str = "/opt/conn-server/current/conn-server";
/// The server's state folder in the guest. A clone is one Instance, so it holds one server. `instance.create` empties
/// it before the server's restart, so the template's state never reaches a clone.
pub(crate) const GUEST_CONN_STATE: &str = "/opt/conn-server/state";
/// The task checkout in the guest. It is the Instance workspace path; the golden template provides `/srv` through
/// `/etc/synthetic.conf`.
pub(crate) const GUEST_WORKSPACE: &str = orbit_proto::INSTANCE_WORKSPACE;
/// The task checkout as Conn Server sees it. macOS keeps `/` read-only, so `/etc/synthetic.conf` maps `/srv` to
/// `Users/Shared/srv`, and Conn Server resolves a folder to that real path. The Conn relay launches task threads on
/// this folder (`existing_folder`, no project row); [`GUEST_WORKSPACE`] is the path the guest's commands use.
pub(crate) const GUEST_CONN_WORKSPACE_ROOT: &str = "/Users/Shared/srv/workspace";
/// The guest account's LaunchAgent that runs Conn Server.
pub(crate) const GUEST_CONN_LAUNCH_AGENT: &str = "dev.hardimpact.conn.server";
/// The label of that LaunchAgent in a template baked before [`GUEST_CONN_LAUNCH_AGENT`]. It is used only where the
/// current one is not installed.
pub(crate) const GUEST_CONN_LEGACY_LAUNCH_AGENT: &str = "com.nckrtl.conn-server";

/// A fixed script's wait for the guest: a Git read, a bundle unpack or export, or a receipt read.
pub(crate) const SCRIPT_TIMEOUT: Duration = Duration::from_secs(60);
/// A file copy of a bundle the size cap allows.
pub(crate) const COPY_TIMEOUT: Duration = Duration::from_secs(60);

/// Where a [`Host`] for the next `vmpal` run comes from. It is asked for every run: the account that owns the VMs can
/// change while the agent runs.
pub(crate) trait HostSource: Send + Sync + 'static {
    /// # Errors
    /// The account that owns the VMs cannot be resolved.
    fn host(&self) -> Result<Box<dyn Host>, String>;
}

/// The guests of this Mac.
pub(crate) struct VmGuest<S> {
    source: S,
    ports: Ports,
}

impl<S> VmGuest<S> {
    pub(crate) fn new(source: S, ports: Ports) -> Self {
        Self { source, ports }
    }

    /// VMPal's loopback forward to the clone's Conn Server.
    fn forward(&self, instance: u64) -> Result<SocketAddrV4, String> {
        forward(&self.ports, instance)
    }
}

/// VMPal's loopback forward to the clone of `instance`, from its reservation.
fn forward(ports: &Ports, instance: u64) -> Result<SocketAddrV4, String> {
    let port = ports.get(instance).ok_or_else(|| {
        format!("conn.environment_missing: instance {instance} has no Conn Server forward")
    })?;
    Ok(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port))
}

impl<S: HostSource> VmGuest<S> {
    /// `conn.session_revoke` on the clone's Conn Server ([`revoke`]).
    pub(crate) fn session_revoke(&self, p: &RevokeParams) -> Result<Value, String> {
        let host = self
            .source
            .host()
            .map_err(|_| "vmpal list: account unavailable")?;
        revoke(host.as_ref(), &self.ports, p)
    }

    pub(crate) fn cli_until(
        &self,
        instance: u64,
        args: &[&str],
        deadline: Instant,
    ) -> Result<Zeroizing<String>, String> {
        let host = self
            .source
            .host()
            .map_err(|_| format!("{}: account unavailable", cli_step(args)))?;
        conn_cli(host.as_ref(), instance, args, deadline)
    }
}

/// `conn.session_revoke` ([`conn_guest::session_revoke`]) on the clone's Conn Server, as Linux revokes it: the server
/// refuses the sessions' new requests and closes their open sockets, which ends the streams the private route carries.
/// A clone VMPal no longer lists holds none.
pub(crate) fn revoke(host: &dyn Host, ports: &Ports, p: &RevokeParams) -> Result<Value, String> {
    let deadline = conn_guest::session_deadline();
    let list = session_output(host, &VmpalCommand::List, "vmpal list", deadline)?;
    let clones = parse_list(&list).map_err(|_| "vmpal list: invalid VM list")?;
    let name = clone_name(p.instance_id);
    if !clones.iter().any(|vm| vm.name == name) {
        return Ok(p.none_held());
    }
    conn_guest::session_revoke(
        &|args, deadline| conn_cli(host, p.instance_id, args, deadline),
        &|| forward(ports, p.instance_id),
        p,
        deadline,
    )
}

/// Runs the server's CLI in the clone of `instance`, on the clone's own state. Only the CLI's output is read: a failure
/// names its exit, never its output, which can hold a token.
fn conn_cli(
    host: &dyn Host,
    instance: u64,
    args: &[&str],
    deadline: Instant,
) -> Result<Zeroizing<String>, String> {
    let step = cli_step(args);
    let timeout = deadline.saturating_duration_since(Instant::now());
    // VMPal rounds every sub-second timeout up to a second. Do not start a mutation then.
    if timeout < Duration::from_secs(1) {
        return Err(format!("{step}: timed out"));
    }
    let script = resolver_script(&GUEST_CONN_CANDIDATES);
    let argv = ["/bin/sh", "-c", script.as_str(), "_"]
        .into_iter()
        .chain(args.iter().copied())
        .chain(["--base-dir", GUEST_CONN_STATE])
        .map(str::to_owned)
        .collect();
    let command = VmpalCommand::Exec {
        name: clone_name(instance),
        cwd: None,
        timeout,
        command: argv,
    };
    session_output(host, &command, step, deadline)
}

/// Where the guest's server may be, in the order the CLI tries them.
struct Candidates<'a> {
    /// Relative to the guest account's home. Skipped when no absolute home resolves.
    home_relative: &'a str,
    system: &'a str,
    legacy: &'a str,
}

const GUEST_CONN_CANDIDATES: Candidates<'static> = Candidates {
    home_relative: GUEST_CONN_USER_BINARY,
    system: GUEST_CONN_SYSTEM_BINARY,
    legacy: GUEST_CONN_LEGACY_BINARY,
};

/// Resolve the same candidates locally inside the maintenance guest.
#[cfg(target_os = "macos")]
pub(in crate::macos) fn provider_server(home: &Path) -> Option<std::path::PathBuf> {
    use std::os::unix::fs::PermissionsExt as _;
    [
        home.join(GUEST_CONN_CANDIDATES.home_relative),
        GUEST_CONN_CANDIDATES.system.into(),
        GUEST_CONN_CANDIDATES.legacy.into(),
    ]
    .into_iter()
    .find(|p| {
        p.metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    })
}

/// The label of the Conn Server LaunchAgent installed in the maintenance guest, and its definition.
#[cfg(target_os = "macos")]
pub(in crate::macos) fn provider_launch_agent(
    home: &Path,
) -> Option<(&'static str, std::path::PathBuf)> {
    [GUEST_CONN_LAUNCH_AGENT, GUEST_CONN_LEGACY_LAUNCH_AGENT]
        .into_iter()
        .map(|label| {
            let plist = home.join(format!("Library/LaunchAgents/{label}.plist"));
            (label, plist)
        })
        .find(|(_, plist)| plist.is_file())
}

/// A `/bin/sh -c` script, run as `sh -c <script> _ <args>...`, that execs the first candidate that is an executable
/// regular file with the arguments verbatim, or exits 125 when none is. The arguments are never part of the script
/// and never reach the shell's parser; only the fixed candidate paths are, single-quoted.
///
/// The home is `HOME` when it is absolute, else the account's passwd entry (`dscl` on macOS, `getent` elsewhere);
/// without an absolute home the home candidate is skipped.
fn resolver_script(candidates: &Candidates<'_>) -> String {
    let home_relative = sh_quote(candidates.home_relative);
    let system = sh_quote(candidates.system);
    let legacy = sh_quote(candidates.legacy);
    format!(
        r#"runnable() {{ [ -f "$1" ] && [ -x "$1" ]; }}
home=
case "${{HOME-}}" in
/*) home=$HOME ;;
*)
  user=$(/usr/bin/id -un 2>/dev/null) || user=
  if [ -n "$user" ]; then
    if [ -x /usr/bin/dscl ]; then
      home=$(/usr/bin/dscl . -read "/Users/$user" NFSHomeDirectory 2>/dev/null | /usr/bin/sed -n 's/^NFSHomeDirectory: *//p')
    elif command -v getent >/dev/null 2>&1; then
      home=$(getent passwd "$user" 2>/dev/null | cut -d: -f6)
    fi
  fi
  case "$home" in /*) ;; *) home= ;; esac
  ;;
esac
if [ -n "$home" ] && runnable "$home"/{home_relative}; then exec "$home"/{home_relative} "$@"; fi
for cand in {system} {legacy}; do
  if runnable "$cand"; then exec "$cand" "$@"; fi
done
exit 125
"#
    )
}

/// `text` as one single-quoted shell word.
fn sh_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

// Only fixed labels may enter a receipt. Arguments can include a client label or a session id.
fn cli_step(args: &[&str]) -> &'static str {
    match args {
        ["auth", "session", "list", ..] => "vmpal exec: conn-server auth session list",
        ["auth", "session", "revoke", ..] => "vmpal exec: conn-server auth session revoke",
        ["auth", "session", "issue", ..] => "vmpal exec: conn-server auth session issue",
        _ => "vmpal exec",
    }
}

fn session_output(
    host: &dyn Host,
    command: &VmpalCommand,
    step: &'static str,
    deadline: Instant,
) -> Result<Zeroizing<String>, String> {
    let CmdOutput {
        success,
        code,
        signal,
        stdout,
        stderr,
    } = host.run_until(command, deadline).map_err(|error| {
        let reason = match error.as_str() {
            "timed out" => "timed out",
            "cancelled" => "cancelled",
            _ if error.starts_with("cannot start:") => "spawn failed",
            _ if error.starts_with("cannot wait:") => "wait failed",
            _ => "execution failed",
        };
        format!("{step}: {reason}")
    })?;
    let stdout = Zeroizing::new(stdout);
    let _stderr = Zeroizing::new(stderr);
    if success {
        return Ok(stdout);
    }
    Err(match (code, signal) {
        (Some(124), _) => format!("{step}: exit 124 (timed out)"),
        (Some(125), _) => format!("{step}: exit 125 (could not run)"),
        (Some(code), _) => format!("{step}: exit {code}"),
        (_, Some(signal)) => format!("{step}: signal {signal}"),
        _ => format!("{step}: no exit status"),
    })
}

/// Reads the receipt named `handoff` from the clone's checkout.
fn read_receipt(host: &dyn Host, instance: u64, handoff: &str) -> ReceiptFile {
    if !file_id(handoff) {
        return ReceiptFile::Invalid;
    }
    let command = VmpalCommand::Exec {
        name: clone_name(instance),
        cwd: None,
        timeout: SCRIPT_TIMEOUT,
        command: vec![
            "/bin/cat".into(),
            format!("{GUEST_WORKSPACE}/.git/orbit/receipts/{handoff}.json"),
        ],
    };
    let Ok(output) = host.run(&command) else {
        return ReceiptFile::Unreadable;
    };
    if !output.success {
        return if output.stderr.contains("No such file") {
            ReceiptFile::Missing
        } else {
            ReceiptFile::Unreadable
        };
    }
    if output.stdout.len() > MAX_RECEIPT_BYTES || output.stdout.contains('\u{FFFD}') {
        ReceiptFile::Invalid
    } else {
        ReceiptFile::Present(output.stdout)
    }
}

impl<S: HostSource> Guest for VmGuest<S> {
    fn origin(&self, instance: u64) -> Result<String, String> {
        Ok(format!("http://{}", self.forward(instance)?))
    }

    fn running_origin(&self, instance: u64) -> Result<String, String> {
        let host = self
            .source
            .host()
            .map_err(|_| "conn.unavailable: vmpal list: account unavailable")?;
        let list = session_output(
            host.as_ref(),
            &VmpalCommand::List,
            "vmpal list",
            conn_guest::session_deadline(),
        )
        .map_err(|error| format!("conn.unavailable: {error}"))?;
        let clones =
            parse_list(&list).map_err(|_| "conn.unavailable: vmpal list: invalid VM list")?;
        let name = clone_name(instance);
        let running = clones.iter().any(|vm| {
            vm.name == name
                && vm
                    .state
                    .as_deref()
                    .is_some_and(|state| state.eq_ignore_ascii_case("running"))
        });
        if !running {
            return Err(format!(
                "conn.unavailable: the clone of instance {instance} is not running"
            ));
        }
        self.origin(instance)
    }

    fn cli(&self, instance: u64, args: &[&str]) -> Result<Zeroizing<String>, String> {
        self.cli_until(instance, args, conn_guest::session_deadline())
    }

    fn sync_home_files(
        &self,
        instance: u64,
        files: &[AgentHomeFile],
        deadline: Instant,
    ) -> Result<(), String> {
        let host = self
            .source
            .host()
            .map_err(|_| "the account that owns the VMs is unavailable")?;
        sync_home_files(host.as_ref(), instance, files, deadline)
    }

    fn receipt(&self, instance: u64, handoff: &str) -> ReceiptFile {
        match self.source.host() {
            Ok(host) => read_receipt(host.as_ref(), instance, handoff),
            Err(_) => ReceiptFile::Unreadable,
        }
    }
}

/// An absolute path inside the workspace without `..`, as the Linux executor admits one.
pub(crate) fn in_workspace(path: &str) -> bool {
    (path == GUEST_WORKSPACE || path.starts_with(&format!("{GUEST_WORKSPACE}/")))
        && !path.split('/').any(|part| part == "..")
        && !path.contains(['\n', '\r', '\0'])
}

/// A file this agent puts into or takes out of the guest: one plain name in the guest account's home, never a path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GuestFile(String);

impl GuestFile {
    /// A fresh name `orbit-<kind>-<random>.bundle`; `kind` is a fixed lowercase word.
    pub(crate) fn new(kind: &str) -> Self {
        Self(format!("orbit-{kind}-{}.bundle", Uuid::new_v4().simple()))
    }

    pub(crate) fn name(&self) -> &str {
        &self.0
    }
}

/// One task Instance's VM, as the task orders reach it.
pub(crate) struct GuestVm<'a> {
    host: &'a dyn Host,
    vm: String,
}

impl<'a> GuestVm<'a> {
    pub(crate) fn new(host: &'a dyn Host, instance_id: u64) -> Self {
        Self {
            host,
            vm: clone_name(instance_id),
        }
    }

    /// Runs `command` in the workspace without a shell. `Err` means VMPal could not run it to an exit status.
    pub(crate) fn exec(
        &self,
        command: Vec<String>,
        timeout: Duration,
    ) -> Result<CmdOutput, String> {
        self.host.run(&VmpalCommand::Exec {
            name: self.vm.clone(),
            cwd: Some(GUEST_WORKSPACE.into()),
            timeout,
            command,
        })
    }

    /// Runs `command` in the guest account's home without a shell, for work before the workspace exists.
    pub(crate) fn exec_in_home(
        &self,
        command: Vec<String>,
        timeout: Duration,
    ) -> Result<CmdOutput, String> {
        self.host.run(&VmpalCommand::Exec {
            name: self.vm.clone(),
            cwd: None,
            timeout,
            command,
        })
    }

    /// Runs a fixed `body` under `bash -ec`, after [`HardenedGit::SHELL_PREAMBLE`], with `args` as `$1`, `$2`, and so on.
    pub(crate) fn bash(
        &self,
        body: &str,
        args: &[&str],
        timeout: Duration,
    ) -> Result<CmdOutput, String> {
        let mut command = vec![
            "/bin/bash".to_owned(),
            "-ec".to_owned(),
            HardenedGit::script(body),
            "orbit-guest".to_owned(),
        ];
        command.extend(args.iter().map(|arg| (*arg).to_owned()));
        self.exec(command, timeout)
    }

    /// Copies a host file into the guest account's home as `file`.
    pub(crate) fn put(&self, from: &Path, file: &GuestFile) -> Result<(), String> {
        self.copy(path_text(from)?, format!("{}:{}", self.vm, file.name()))
    }

    /// Copies `file` out of the guest account's home to the host path `to`.
    pub(crate) fn take(&self, file: &GuestFile, to: &Path) -> Result<(), String> {
        self.copy(format!("{}:{}", self.vm, file.name()), path_text(to)?)
    }

    /// Removes `file` from the guest. A failure leaves one inert file in the home folder, so it is only logged.
    pub(crate) fn discard(&self, file: &GuestFile) {
        let body = r#"/bin/rm -f -- "$(cd ~ && pwd)/$1""#;
        match self.bash(body, &[file.name()], SCRIPT_TIMEOUT) {
            Ok(output) if output.success => {}
            Ok(output) => {
                tracing::warn!(vm = %self.vm, detail = %describe(&output), "could not remove a guest file")
            }
            Err(error) => tracing::warn!(vm = %self.vm, %error, "could not remove a guest file"),
        }
    }

    fn copy(&self, from: String, to: String) -> Result<(), String> {
        let output = self.host.run(&VmpalCommand::Copy {
            from,
            to,
            timeout: COPY_TIMEOUT,
        })?;
        if output.success {
            Ok(())
        } else {
            Err(format!("vmpal cp failed: {}", describe(&output)))
        }
    }
}

fn path_text(path: &Path) -> Result<String, String> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| "a host path is not UTF-8".to_owned())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::process::{Command, Stdio};

    use super::super::lifecycle::fake::{FakeHost, exit_error, ok};
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn mac_provider_guest_uses_the_installed_conn_label() {
        let home = tempfile::tempdir().unwrap();
        let agents = home.path().join("Library/LaunchAgents");
        std::fs::create_dir_all(&agents).unwrap();
        assert_eq!(provider_launch_agent(home.path()), None);
        // The current label wins over the earlier one.
        for label in ["com.nckrtl.conn-server", "dev.hardimpact.conn.server"] {
            let plist = agents.join(format!("{label}.plist"));
            std::fs::write(&plist, "").unwrap();
            assert_eq!(provider_launch_agent(home.path()), Some((label, plist)));
        }
    }

    /// A Mac whose VM-owning account cannot be resolved.
    struct NoAccount;

    impl HostSource for NoAccount {
        fn host(&self) -> Result<Box<dyn Host>, String> {
            Err("no primary account".into())
        }
    }

    #[test]
    fn the_cli_runs_in_the_clone_on_its_own_state_with_no_token_in_the_arguments() {
        let host = FakeHost::default();
        host.answer("exec", ok(r#"{"sessionId":"s","token":"t"}"#));
        let out = conn_cli(
            &host,
            7,
            &["auth", "session", "list", "--json"],
            Instant::now() + Duration::from_secs(7),
        )
        .unwrap();
        assert_eq!(out.as_str(), r#"{"sessionId":"s","token":"t"}"#);
        let runs = host.runs.borrow();
        let args = runs[0].args();
        let seconds = args[3].strip_suffix('s').unwrap().parse::<u64>().unwrap();
        assert!((1..=7).contains(&seconds));
        assert_eq!(
            args,
            [
                "exec",
                "orbit-task-7",
                "--timeout",
                args[3].as_str(),
                "--",
                "/bin/sh",
                "-c",
                resolver_script(&GUEST_CONN_CANDIDATES).as_str(),
                "_",
                "auth",
                "session",
                "list",
                "--json",
                "--base-dir",
                GUEST_CONN_STATE
            ]
        );
    }

    /// Candidate servers in a temporary folder. The home candidate's relative path is unique, so a home the test does
    /// not control (the passwd fallback) never holds it, and no candidate names a real install.
    struct Fixture {
        dir: tempfile::TempDir,
        home_relative: String,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().expect("tempdir");
            let home_relative = format!(
                "orbit-test-{}/Conn Server.app/Contents/MacOS/conn-server",
                Uuid::new_v4()
            );
            Self { dir, home_relative }
        }

        fn home(&self) -> PathBuf {
            self.dir.path().join("home")
        }

        fn user(&self) -> PathBuf {
            self.home().join(&self.home_relative)
        }

        fn system(&self) -> PathBuf {
            self.dir
                .path()
                .join("Applications/Conn Server.app/Contents/MacOS/conn-server")
        }

        fn legacy(&self) -> PathBuf {
            self.dir.path().join("opt/conn-server/current/conn-server")
        }

        /// A server at `path` that prints its name and then each argument on its own line.
        fn server(&self, path: &Path, name: &str) {
            self.file(
                path,
                &format!("#!/bin/sh\nprintf '%s\\n' {name} \"$@\"\n"),
                0o755,
            );
        }

        fn file(&self, path: &Path, content: &str, mode: u32) {
            use std::os::unix::fs::PermissionsExt;
            std::fs::create_dir_all(path.parent().expect("parent")).expect("parent");
            std::fs::write(path, content).expect("write");
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).expect("mode");
        }

        /// A searchable directory where a server would be.
        fn directory(&self, path: &Path) {
            std::fs::create_dir_all(path).expect("directory");
        }

        /// Runs the resolver as `vmpal exec` would, with `home` as `HOME` (`None` unsets it).
        fn run(&self, home: Option<&str>, args: &[&str]) -> std::process::Output {
            let system = self.system().display().to_string();
            let legacy = self.legacy().display().to_string();
            let script = resolver_script(&Candidates {
                home_relative: &self.home_relative,
                system: &system,
                legacy: &legacy,
            });
            let mut command = Command::new("/bin/sh");
            command
                .args(["-c", script.as_str(), "_"])
                .args(args)
                .current_dir(self.dir.path())
                .stdin(Stdio::null());
            match home {
                Some(home) => command.env("HOME", home),
                None => command.env_remove("HOME"),
            };
            command.output().expect("sh runs")
        }

        fn home_text(&self) -> String {
            self.home().display().to_string()
        }
    }

    fn printed(output: &std::process::Output) -> Vec<String> {
        assert!(
            output.status.success(),
            "{output:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout.clone())
            .expect("utf8")
            .lines()
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn the_cli_prefers_the_users_bundle_then_the_system_bundle_then_the_legacy_server() {
        let fixture = Fixture::new();
        let home = fixture.home_text();
        fixture.server(&fixture.legacy(), "legacy");
        assert_eq!(printed(&fixture.run(Some(&home), &["x"])), ["legacy", "x"]);
        fixture.server(&fixture.system(), "system");
        assert_eq!(printed(&fixture.run(Some(&home), &["x"])), ["system", "x"]);
        fixture.server(&fixture.user(), "user");
        assert_eq!(printed(&fixture.run(Some(&home), &["x"])), ["user", "x"]);
    }

    #[test]
    fn the_cli_gets_its_arguments_verbatim_and_none_reach_the_shell() {
        let fixture = Fixture::new();
        let home = fixture.home_text();
        fixture.server(&fixture.user(), "user");
        let marker = fixture.dir.path().join("pwned");
        let touch = format!("$(touch {})", marker.display());
        let args = [
            "auth",
            "two words",
            touch.as_str(),
            "`id`",
            "; touch pwned",
            "'single' \"double\"",
            "$HOME",
            "*",
            "",
            "--base-dir",
            GUEST_CONN_STATE,
        ];
        let mut expected = vec!["user"];
        expected.extend(args);
        assert_eq!(printed(&fixture.run(Some(&home), &args)), expected);
        assert!(!marker.exists());
        assert!(!fixture.dir.path().join("pwned").exists());
    }

    #[test]
    fn the_cli_skips_what_cannot_run_and_exits_125_when_nothing_can() {
        let fixture = Fixture::new();
        let home = fixture.home_text();
        fixture.file(&fixture.user(), "#!/bin/sh\necho user\n", 0o644);
        fixture.directory(&fixture.system());
        fixture.directory(&fixture.legacy());
        let output = fixture.run(Some(&home), &["x"]);
        assert_eq!(output.status.code(), Some(125));
        assert!(output.stdout.is_empty());

        std::fs::remove_dir(fixture.legacy()).expect("rmdir");
        fixture.server(&fixture.legacy(), "legacy");
        assert_eq!(printed(&fixture.run(Some(&home), &["x"])), ["legacy", "x"]);
    }

    #[test]
    fn a_relative_or_unset_home_skips_the_home_candidate() {
        let fixture = Fixture::new();
        // A relative `HOME` would find this from the working directory; it must not be used.
        fixture.server(
            &fixture.dir.path().join("home").join(&fixture.home_relative),
            "relative",
        );
        fixture.server(&fixture.legacy(), "legacy");
        for home in [Some("home"), Some(""), None] {
            assert_eq!(
                printed(&fixture.run(home, &["x"])),
                ["legacy", "x"],
                "{home:?}"
            );
        }
        std::fs::remove_file(fixture.legacy()).expect("rm");
        for home in [Some("home"), None] {
            assert_eq!(
                fixture.run(home, &["x"]).status.code(),
                Some(125),
                "{home:?}"
            );
        }
    }

    #[test]
    fn the_production_candidates_are_quoted_whole() {
        let script = resolver_script(&GUEST_CONN_CANDIDATES);
        assert!(script.contains(&format!("\"$home\"/'{GUEST_CONN_USER_BINARY}'")));
        assert!(script.contains(&format!(
            "'{GUEST_CONN_SYSTEM_BINARY}' '{GUEST_CONN_LEGACY_BINARY}'"
        )));
        assert_eq!(sh_quote("it's"), r"'it'\''s'");
    }

    #[test]
    fn a_failed_cli_names_only_the_step_and_status() {
        let secret = "Authorization: Bearer secret https://example.invalid/";
        let failed = |code, signal| {
            Ok(CmdOutput {
                code,
                signal,
                stdout: secret.into(),
                stderr: secret.into(),
                success: false,
            })
        };
        for (verb, result, reason) in [
            ("list", failed(Some(1), None), "exit 1"),
            (
                "revoke",
                failed(Some(125), None),
                "exit 125 (could not run)",
            ),
            ("issue", failed(Some(124), None), "exit 124 (timed out)"),
            ("issue", failed(None, Some(9)), "signal 9"),
            ("list", Err("timed out".into()), "timed out"),
            ("revoke", Err(secret.into()), "execution failed"),
            (
                "issue",
                Err(format!("cannot start: {secret}")),
                "spawn failed",
            ),
        ] {
            let host = FakeHost::default();
            host.answer("exec", result);
            let error = conn_cli(
                &host,
                7,
                &["auth", "session", verb, secret],
                conn_guest::session_deadline(),
            )
            .unwrap_err();
            assert_eq!(
                error,
                format!("vmpal exec: conn-server auth session {verb}: {reason}")
            );
        }
        assert_eq!(cli_step(&["auth", "session", secret]), "vmpal exec");
    }

    #[test]
    fn no_guest_command_starts_without_a_whole_second_left() {
        let host = FakeHost::default();
        let error = conn_cli(
            &host,
            7,
            &["auth", "session", "issue"],
            Instant::now() + Duration::from_millis(500),
        )
        .unwrap_err();
        assert_eq!(
            error,
            "vmpal exec: conn-server auth session issue: timed out"
        );
        assert!(host.runs.borrow().is_empty());
    }

    #[test]
    fn a_receipt_is_read_from_the_checkout_and_judged_like_the_linux_one() {
        let host = FakeHost::default();
        host.answer("exec", ok(r#"{"candidate_commit":"c"}"#));
        assert_eq!(
            read_receipt(&host, 7, "run:thread:3"),
            ReceiptFile::Present(r#"{"candidate_commit":"c"}"#.into())
        );
        assert_eq!(
            host.runs.borrow()[0].args(),
            [
                "exec",
                "orbit-task-7",
                "--timeout",
                "60s",
                "--",
                "/bin/cat",
                "/srv/workspace/.git/orbit/receipts/run:thread:3.json"
            ]
        );
        host.answer("exec", exit_error("cat: x: No such file or directory"));
        assert_eq!(read_receipt(&host, 7, "run:thread:3"), ReceiptFile::Missing);
        host.answer("exec", exit_error("Operation not permitted"));
        assert_eq!(
            read_receipt(&host, 7, "run:thread:3"),
            ReceiptFile::Unreadable
        );
        host.answer("exec", ok(&"x".repeat(MAX_RECEIPT_BYTES + 1)));
        assert_eq!(read_receipt(&host, 7, "run:thread:3"), ReceiptFile::Invalid);
        host.answer("exec", ok("bad \u{FFFD} bytes"));
        assert_eq!(read_receipt(&host, 7, "run:thread:3"), ReceiptFile::Invalid);
    }

    #[test]
    fn a_run_id_that_is_not_one_filename_component_runs_nothing() {
        let host = FakeHost::default();
        assert_eq!(
            read_receipt(&host, 7, "../etc/passwd"),
            ReceiptFile::Invalid
        );
        assert!(host.runs.borrow().is_empty());
    }

    #[tokio::test]
    async fn model_family_relay_uses_only_the_running_clones_loopback_forward() {
        use axum::{
            Json, Router,
            http::HeaderMap,
            routing::{get, post},
        };
        use orbit_agent::{conn_guest::GuestInstances, conn_relay::Relay};
        use orbit_proto::rpc::ModelCatalogDeliver;
        use serde_json::json;

        struct Source(&'static str);
        impl HostSource for Source {
            fn host(&self) -> Result<Box<dyn Host>, String> {
                let host = FakeHost::default();
                host.answer(
                    "list",
                    ok(&json!({"vms":[{"name":"orbit-task-7","state":self.0}]}).to_string()),
                );
                host.answer("exec", ok(r#"{"sessionId":"0b6f1f0e-3c2a-4b8e-9d4f-2a1b3c4d5e6f","token":"fake-prompt"}"#));
                Ok(Box::new(host))
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let ports = Ports::new(dir.path());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        ports
            .reserve(
                7,
                &super::super::Reservation {
                    port: listener.local_addr().unwrap().port(),
                    listen: Ipv4Addr::new(10, 44, 0, 6),
                    environment: "env-7".into(),
                    remote_control: None,
                },
            )
            .unwrap();
        let router = Router::new()
            .route(
                "/.well-known/conn/environment",
                get(|| async { Json(json!({"environmentId":"env-7"})) }),
            )
            .route(
                "/api/orbit/model-catalog",
                post(|headers: HeaderMap, Json(body): Json<Value>| async move {
                    assert!(headers["authorization"] == "Bearer fake-prompt");
                    assert_eq!(body["environmentId"], "env-7");
                    Json(json!({"revision":body["revision"],"applied":true}))
                }),
            );
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let call = ModelCatalogDeliver {
            instance_id: Some(7),
            environment_id: "env-7".into(),
            catalog: serde_json::from_value(
                json!({"schema_version":1,"revision":7,"families":[],"models":[]}),
            )
            .unwrap(),
        };
        let send = async |state| {
            let guest = GuestInstances::new(VmGuest::new(Source(state), ports.clone()));
            Relay::new(guest, "/srv/workspace")
                .unwrap()
                .model_catalog_deliver(call.clone(), |_| unreachable!())
                .await
        };
        assert!(send("stopped").await.is_err());
        assert_eq!(send("running").await.unwrap().revision, 7);
    }

    #[test]
    fn the_guest_is_reached_at_its_reserved_loopback_port_and_nowhere_else() {
        let dir = tempfile::tempdir().unwrap();
        let ports = Ports::new(dir.path());
        let guest = VmGuest::new(NoAccount, ports.clone());
        assert!(
            guest
                .origin(7)
                .unwrap_err()
                .starts_with("conn.environment_missing")
        );
        ports
            .reserve(
                7,
                &super::super::ports::Reservation {
                    port: 41000,
                    listen: Ipv4Addr::new(10, 44, 0, 6),
                    environment: "env-7".into(),
                    remote_control: None,
                },
            )
            .unwrap();
        assert_eq!(guest.origin(7).unwrap(), "http://127.0.0.1:41000");
        ports.release(7).unwrap();
        assert!(guest.origin(7).is_err());
    }

    #[test]
    fn an_unresolvable_account_fails_the_call_without_running_vmpal() {
        let dir = tempfile::tempdir().unwrap();
        let guest = VmGuest::new(NoAccount, Ports::new(dir.path()));
        assert!(guest.cli(7, &["auth"]).is_err());
        assert_eq!(guest.receipt(7, "run:t:1"), ReceiptFile::Unreadable);
        assert_eq!(
            guest
                .sync_home_files(7, &[], conn_guest::session_deadline())
                .unwrap_err(),
            "the account that owns the VMs is unavailable"
        );
    }
}

#[cfg(test)]
pub(crate) mod local {
    //! A host that runs `exec` and `cp` on this machine, so the fixed scripts run against real Git on Linux and macOS.

    use std::cell::RefCell;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};

    use super::*;

    /// The guest is a temporary workspace and home folder; `/srv/workspace` in a command maps to the workspace.
    pub(crate) struct LocalGuest {
        pub(crate) workspace: PathBuf,
        pub(crate) home: PathBuf,
        pub(crate) runs: RefCell<Vec<VmpalCommand>>,
        /// Fails the next `cp` of this direction: `into` or `out`.
        pub(crate) copy_fails: RefCell<Option<&'static str>>,
        _dir: tempfile::TempDir,
    }

    impl LocalGuest {
        pub(crate) fn new() -> Self {
            let dir = tempfile::tempdir().expect("tempdir");
            let workspace = dir.path().join("workspace");
            let home = dir.path().join("home");
            std::fs::create_dir_all(&workspace).expect("workspace");
            std::fs::create_dir_all(&home).expect("home");
            Self {
                workspace,
                home,
                runs: RefCell::default(),
                copy_fails: RefCell::default(),
                _dir: dir,
            }
        }

        /// Git on the guest's workspace, as the test's own setup.
        pub(crate) fn git(&self, args: &[&str]) -> String {
            let done = Command::new("/usr/bin/git")
                .args(["-c", "user.name=Orbit", "-c", "user.email=test@orbit.test"])
                .args(args)
                .current_dir(&self.workspace)
                .output()
                .expect("git runs");
            assert!(
                done.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&done.stderr)
            );
            String::from_utf8(done.stdout)
                .expect("utf8")
                .trim()
                .to_owned()
        }

        /// A repository on branch `task` with one commit; returns the commit.
        pub(crate) fn repository(&self) -> String {
            self.git(&["init", "-q", "-b", "task"]);
            std::fs::create_dir_all(self.workspace.join("app")).expect("app");
            std::fs::write(self.workspace.join("app/version"), "first").expect("write");
            self.git(&["add", "-A"]);
            self.git(&["commit", "-qm", "first"]);
            self.git(&["rev-parse", "HEAD"])
        }

        pub(crate) fn commit_file(&self, name: &str, content: &str) -> String {
            std::fs::write(self.workspace.join(name), content).expect("write");
            self.git(&["add", "-A"]);
            self.git(&["commit", "-qm", name]);
            self.git(&["rev-parse", "HEAD"])
        }

        fn local(&self, text: &str) -> String {
            text.replace(GUEST_WORKSPACE, &self.workspace.display().to_string())
        }

        fn guest_side(&self, text: &str) -> Option<PathBuf> {
            text.split_once(':').map(|(_, name)| self.home.join(name))
        }
    }

    fn done(output: &std::process::Output) -> CmdOutput {
        CmdOutput {
            success: output.status.success(),
            code: output.status.code(),
            signal: std::os::unix::process::ExitStatusExt::signal(&output.status),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }

    fn failure(stderr: &str) -> CmdOutput {
        CmdOutput {
            success: false,
            code: Some(1),
            signal: None,
            stdout: String::new(),
            stderr: stderr.into(),
        }
    }

    impl Host for LocalGuest {
        fn run(&self, command: &VmpalCommand) -> Result<CmdOutput, String> {
            self.runs.borrow_mut().push(command.clone());
            match command {
                VmpalCommand::Exec { command, cwd, .. } => {
                    // The workspace, or the guest account's home when no folder is named.
                    let dir = match cwd.as_deref() {
                        Some(GUEST_WORKSPACE) => &self.workspace,
                        None => &self.home,
                        Some(other) => panic!("unexpected cwd {other}"),
                    };
                    let argv: Vec<String> = command.iter().map(|arg| self.local(arg)).collect();
                    let output = Command::new(&argv[0])
                        .args(&argv[1..])
                        .current_dir(dir)
                        .env("HOME", &self.home)
                        .stdin(Stdio::null())
                        .output()
                        .map_err(|error| error.to_string())?;
                    Ok(done(&output))
                }
                VmpalCommand::Copy { from, to, .. } => {
                    let direction = if from.contains(':') && !from.starts_with('/') {
                        "out"
                    } else {
                        "into"
                    };
                    if self.copy_fails.borrow_mut().take() == Some(direction) {
                        return Ok(failure("copy refused"));
                    }
                    let (source, target): (PathBuf, PathBuf) = if direction == "out" {
                        (
                            self.guest_side(from).expect("guest path"),
                            Path::new(to).to_path_buf(),
                        )
                    } else {
                        (
                            Path::new(from).to_path_buf(),
                            self.guest_side(to).expect("guest path"),
                        )
                    };
                    match std::fs::copy(&source, &target) {
                        Ok(_) => Ok(CmdOutput {
                            success: true,
                            code: Some(0),
                            ..CmdOutput::default()
                        }),
                        Err(error) => Ok(failure(&error.to_string())),
                    }
                }
                other => panic!("unexpected {other:?}"),
            }
        }

        fn copy_in(&self, _: &str, _: &str, _: &[u8]) -> Result<CmdOutput, String> {
            unreachable!("the git helpers copy files with `VmpalCommand::Copy`")
        }
    }
}
