//! Fixed argv vectors for the bundled `VMPalMachine --cli`, run as `primary_user` through `launchctl asuser`.
//!
//! Nothing here goes through a shell: every element is its own argument, and names reach it only after
//! [`super::names`] validated them. VMPal addresses every VM by name, so no bundle path is ever built here.

/// The CLI entry point. The plain `VMPal` app binary is GUI-only.
pub(crate) const VMPAL_CLI: &str =
    "/Applications/VMPal.app/Contents/Helpers/VMPalMachine.app/Contents/MacOS/VMPalMachine";

use std::time::Duration;

/// A host that a test plays. It runs one VM operation at a time of its own, as each Mac does: the tests of one process are
/// different Macs, and none waits for the VMs of another.
#[cfg(test)]
pub(crate) struct StandIn {
    /// What it has for [`VMPAL_CLI`].
    cli: String,
    pub(super) operations: std::sync::Mutex<()>,
}

#[cfg(test)]
impl StandIn {
    /// It stays until the process ends, like the lock of a real host.
    pub(crate) fn new(cli: String) -> &'static Self {
        Box::leak(Box::new(Self {
            cli,
            operations: std::sync::Mutex::new(()),
        }))
    }
}

#[cfg(test)]
thread_local! {
    /// The host that this thread's VM operations are for, in place of this one.
    pub(crate) static STAND_IN: std::cell::Cell<Option<&'static StandIn>> =
        const { std::cell::Cell::new(None) };
}

fn vmpal_cli() -> String {
    #[cfg(test)]
    if let Some(host) = STAND_IN.get() {
        return host.cli.clone();
    }
    VMPAL_CLI.into()
}

/// The guest port Conn Server listens on; the host forwards one of its own ports to it.
pub(crate) const GUEST_CONN_PORT: u16 = 3773;

/// A guest display that VMPal's `set --display <width>x<height>@<scale>` configures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DisplayPreset {
    /// 1440x900 points at 2x (2880x1800 pixels): the Conn screen view's default, so the guest desktop and the
    /// streamed frames have the same logical size.
    Retina1440x900,
}

impl DisplayPreset {
    /// The value of `--display`.
    pub(crate) const fn arg(self) -> &'static str {
        match self {
            Self::Retina1440x900 => "1440x900@2x",
        }
    }
}

/// One `vmpal` subcommand with its arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum VmpalCommand {
    /// `clone <template> --name <clone>`: a copy-on-write copy of a shut-down template, which is not changed.
    Clone { template: String, clone: String },
    /// `set <name> --network on --network-mode shared --forward <host_port>:3773 [--forward <remote_control>:3780]
    /// [--vsock-forward 5780:<vm_link>:to-mac] --clipboard off --drag-and-drop off [--display <preset>]`: NAT
    /// networking switched on, the Conn Server forward, the Remote Control forward when the Instance has its port, the
    /// guest's state link into the host socket the Orbit Agent listens on ([`orbit_proto::vm_link`]), no clipboard or
    /// drag-and-drop sharing with the host and, for a task VM, its display.
    Configure {
        name: String,
        host_port: u16,
        remote_control: Option<u16>,
        vm_link: Option<String>,
        display: Option<DisplayPreset>,
    },
    /// Maintenance uses NAT without a task forward, display or state link.
    Isolate { name: String },
    /// Change the display name of a stopped VM, retaining its UUID.
    Rename { name: String, to: String },
    /// `set <name> --unshare <folder>`: removes one shared folder, named by its path or its name.
    Unshare { name: String, folder: String },
    /// `start <name> --background --wait`: headless, returning once the guest can run commands.
    Start { name: String },
    /// `stop <name> [--force]`: shuts the VM down, or turns it off at once with `force`.
    Stop { name: String, force: bool },
    /// `delete <name> --force --permanently`: turns the VM off if it runs and deletes it for good.
    Delete { name: String },
    /// Reconciliation never grants permission to power off a VM.
    DeleteStopped { name: String },
    /// `list --json`.
    List,
    /// `status <name> --json`.
    Status { name: String },
    /// `info <name> --json`: the VM's settings, including its clipboard, drag-and-drop and shared folders.
    Info { name: String },
    /// `exec <name> [--cwd <dir>] --timeout <secs>s -- <command>...`: runs `command` in the guest without a shell, as
    /// the guest account. It exits with the command's status (124 on timeout, 125 when it cannot run) and prints UTF-8
    /// text only, so binary files travel with [`Self::Copy`].
    Exec {
        name: String,
        cwd: Option<String>,
        timeout: Duration,
        command: Vec<String>,
    },
    /// `cp --timeout <secs>s <from> <to>`: one side is a host path, the other `<VM>:<path>` relative to the guest
    /// account's home.
    Copy {
        from: String,
        to: String,
        timeout: Duration,
    },
}

/// A timeout as VMPal's `--timeout <duration>` reads it: whole seconds, at least one.
fn duration_arg(timeout: Duration) -> String {
    format!("{}s", timeout.as_secs().max(1))
}

impl VmpalCommand {
    /// The arguments after `--cli`.
    pub(crate) fn args(&self) -> Vec<String> {
        match self {
            Self::Clone { template, clone } => vec![
                "clone".into(),
                template.clone(),
                "--name".into(),
                clone.clone(),
            ],
            Self::Configure { name, .. } | Self::Isolate { name } => {
                let mut args = vec![
                    "set".into(),
                    name.clone(),
                    "--network".into(),
                    "on".into(),
                    "--network-mode".into(),
                    "shared".into(),
                ];
                if let Self::Configure {
                    host_port,
                    remote_control,
                    vm_link,
                    ..
                } = self
                {
                    args.extend(["--forward".into(), format!("{host_port}:{GUEST_CONN_PORT}")]);
                    if let Some(port) = remote_control {
                        args.extend([
                            "--forward".to_owned(),
                            format!("{port}:{}", orbit_proto::remote_control::GUEST_PORT),
                        ]);
                    }
                    if let Some(socket) = vm_link {
                        args.extend([
                            "--vsock-forward".to_owned(),
                            format!("{}:{socket}:to-mac", orbit_proto::vm_link::VSOCK_PORT),
                        ]);
                    }
                }
                args.extend([
                    "--clipboard".into(),
                    "off".into(),
                    "--drag-and-drop".into(),
                    "off".into(),
                ]);
                if let Self::Configure {
                    display: Some(display),
                    ..
                } = self
                {
                    args.extend(["--display".to_owned(), display.arg().to_owned()]);
                }
                args
            }
            Self::Rename { name, to } => {
                vec!["set".into(), name.clone(), "--name".into(), to.clone()]
            }
            Self::Unshare { name, folder } => {
                vec![
                    "set".into(),
                    name.clone(),
                    "--unshare".into(),
                    folder.clone(),
                ]
            }
            Self::Start { name } => vec![
                "start".into(),
                name.clone(),
                "--background".into(),
                "--wait".into(),
            ],
            Self::Stop { name, force } => {
                let mut args = vec!["stop".to_owned(), name.clone()];
                if *force {
                    args.push("--force".into());
                }
                args
            }
            Self::Delete { name } => vec![
                "delete".into(),
                name.clone(),
                "--force".into(),
                "--permanently".into(),
            ],
            Self::DeleteStopped { name } => {
                vec!["delete".into(), name.clone(), "--permanently".into()]
            }
            Self::List => vec!["list".into(), "--json".into()],
            Self::Status { name } => vec!["status".into(), name.clone(), "--json".into()],
            Self::Info { name } => vec!["info".into(), name.clone(), "--json".into()],
            Self::Exec {
                name,
                cwd,
                timeout,
                command,
            } => {
                let mut args = vec!["exec".to_owned(), name.clone()];
                if let Some(cwd) = cwd {
                    args.extend(["--cwd".to_owned(), cwd.clone()]);
                }
                args.extend(["--timeout".to_owned(), duration_arg(*timeout), "--".into()]);
                args.extend(command.iter().cloned());
                args
            }
            Self::Copy { from, to, timeout } => vec![
                "cp".into(),
                "--timeout".into(),
                duration_arg(*timeout),
                from.clone(),
                to.clone(),
            ],
        }
    }
}

/// The full argv of `command`.
///
/// With `run_as` (the root LaunchDaemon) it enters the user's GUI session with `launchctl asuser <uid>` and drops to
/// that user with `sudo -H -u #<uid>`, the way `macos::host` runs every user command: the VM then lives in the
/// user's VMPal library and belongs to the user. Without it (a developer's own run) the CLI runs directly.
pub(crate) fn argv(run_as: Option<u32>, command: &VmpalCommand) -> Vec<String> {
    let mut argv: Vec<String> = Vec::new();
    if let Some(uid) = run_as {
        argv.extend(
            [
                "/bin/launchctl",
                "asuser",
                &uid.to_string(),
                "/usr/bin/sudo",
                "-n",
                "-H",
                "-u",
                &format!("#{uid}"),
                "--",
            ]
            .map(str::to_owned),
        );
    }
    argv.push(vmpal_cli());
    argv.push("--cli".into());
    argv.extend(command.args());
    argv
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_daemon_runs_vmpal_as_the_user_through_launchctl_asuser() {
        let argv = argv(
            Some(501),
            &VmpalCommand::Start {
                name: "orbit-task-7".into(),
            },
        );
        assert_eq!(
            argv,
            [
                "/bin/launchctl",
                "asuser",
                "501",
                "/usr/bin/sudo",
                "-n",
                "-H",
                "-u",
                "#501",
                "--",
                VMPAL_CLI,
                "--cli",
                "start",
                "orbit-task-7",
                "--background",
                "--wait",
            ]
        );
    }

    /// Polar's release VM clones and starts with these vectors and never runs `set`, so a display preset for task
    /// VMs leaves its argv as it was.
    #[test]
    fn polar_clone_and_start_vectors_take_no_display() {
        assert_eq!(
            VmpalCommand::Clone {
                template: "nick-vm".into(),
                clone: "polar-release-1".into(),
            }
            .args(),
            ["clone", "nick-vm", "--name", "polar-release-1"]
        );
        assert_eq!(
            VmpalCommand::Start {
                name: "polar-release-1".into(),
            }
            .args(),
            ["start", "polar-release-1", "--background", "--wait"]
        );
    }

    #[test]
    fn a_developer_run_calls_the_cli_directly() {
        assert_eq!(
            argv(None, &VmpalCommand::List),
            [VMPAL_CLI, "--cli", "list", "--json"]
        );
    }

    /// Each vector is the syntax of the installed VMPal's `--cli --help`: `clone` takes names, `--network` is
    /// `on|off`, and the NAT mode is `--network-mode shared`.
    #[test]
    fn subcommands_are_fixed_argument_vectors() {
        assert_eq!(
            VmpalCommand::Configure {
                name: "orbit-task-7".into(),
                host_port: 41000,
                remote_control: None,
                vm_link: None,
                display: None,
            }
            .args(),
            [
                "set",
                "orbit-task-7",
                "--network",
                "on",
                "--network-mode",
                "shared",
                "--forward",
                "41000:3773",
                "--clipboard",
                "off",
                "--drag-and-drop",
                "off"
            ]
        );
        assert_eq!(
            VmpalCommand::Configure {
                name: "orbit-task-7".into(),
                host_port: 41000,
                remote_control: Some(41001),
                vm_link: Some("/var/run/orbit-vm-link/7.sock".into()),
                display: Some(DisplayPreset::Retina1440x900),
            }
            .args(),
            [
                "set",
                "orbit-task-7",
                "--network",
                "on",
                "--network-mode",
                "shared",
                "--forward",
                "41000:3773",
                "--forward",
                "41001:3780",
                "--vsock-forward",
                "5780:/var/run/orbit-vm-link/7.sock:to-mac",
                "--clipboard",
                "off",
                "--drag-and-drop",
                "off",
                "--display",
                "1440x900@2x"
            ]
        );
        assert_eq!(
            VmpalCommand::Delete { name: "x".into() }.args(),
            ["delete", "x", "--force", "--permanently"]
        );
        assert_eq!(
            VmpalCommand::Status { name: "x".into() }.args(),
            ["status", "x", "--json"]
        );
        assert_eq!(
            VmpalCommand::Info { name: "x".into() }.args(),
            ["info", "x", "--json"]
        );
        assert_eq!(
            VmpalCommand::Unshare {
                name: "x".into(),
                folder: "/Users/nick/Shared Code".into(),
            }
            .args(),
            ["set", "x", "--unshare", "/Users/nick/Shared Code"]
        );
        assert_eq!(
            VmpalCommand::Stop {
                name: "x".into(),
                force: false,
            }
            .args(),
            ["stop", "x"]
        );
        assert_eq!(
            VmpalCommand::Stop {
                name: "x".into(),
                force: true,
            }
            .args(),
            ["stop", "x", "--force"]
        );
        assert_eq!(
            VmpalCommand::Clone {
                template: "mac-base".into(),
                clone: "orbit-task-7".into(),
            }
            .args(),
            ["clone", "mac-base", "--name", "orbit-task-7"]
        );
    }

    /// `exec` and `cp` as the installed VMPal's `--cli --help` spells them: the guest command follows `--`, and
    /// `cp` takes the host path and `<VM>:<path>` in either order.
    #[test]
    fn exec_and_cp_are_fixed_argument_vectors() {
        let exec = VmpalCommand::Exec {
            name: "orbit-task-7".into(),
            cwd: Some("/srv/workspace".into()),
            timeout: Duration::from_secs(90),
            command: vec!["/bin/bash".into(), "-ec".into(), "echo $1; ls".into()],
        };
        assert_eq!(
            exec.args(),
            [
                "exec",
                "orbit-task-7",
                "--cwd",
                "/srv/workspace",
                "--timeout",
                "90s",
                "--",
                "/bin/bash",
                "-ec",
                "echo $1; ls"
            ]
        );
        let bare = VmpalCommand::Exec {
            name: "x".into(),
            cwd: None,
            timeout: Duration::ZERO,
            command: vec!["/bin/true".into()],
        };
        assert_eq!(
            bare.args(),
            ["exec", "x", "--timeout", "1s", "--", "/bin/true"]
        );
        assert_eq!(
            VmpalCommand::Copy {
                from: "orbit-task-7:out.bundle".into(),
                to: "/tmp/h/out.bundle".into(),
                timeout: Duration::from_secs(30),
            }
            .args(),
            [
                "cp",
                "--timeout",
                "30s",
                "orbit-task-7:out.bundle",
                "/tmp/h/out.bundle"
            ]
        );
    }

    #[test]
    fn copy_in_is_a_fixed_argument_vector_run_as_the_primary_user() {
        let copy = VmpalCommand::Copy {
            from: "/tmp/stage".into(),
            to: "orbit-task-7:.config/orbit/model.env".into(),
            timeout: Duration::from_secs(60),
        };
        assert_eq!(
            argv(Some(501), &copy),
            [
                "/bin/launchctl",
                "asuser",
                "501",
                "/usr/bin/sudo",
                "-n",
                "-H",
                "-u",
                "#501",
                "--",
                VMPAL_CLI,
                "--cli",
                "cp",
                "--timeout",
                "60s",
                "/tmp/stage",
                "orbit-task-7:.config/orbit/model.env",
            ]
        );
    }

    #[test]
    fn a_hostile_looking_name_stays_one_argument() {
        // Validation refuses such names earlier; the vector still never splits or interprets them.
        let argv = argv(
            None,
            &VmpalCommand::Delete {
                name: "a b; rm -rf /".into(),
            },
        );
        assert_eq!(argv.len(), 6);
        assert_eq!(argv[3], "a b; rm -rf /");
    }
}
