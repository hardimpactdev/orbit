//! Fixed argv vectors for the bundled `VMPalMachine --cli`, run as `primary_user` through `launchctl asuser`.
//!
//! Nothing here goes through a shell: every element is its own argument, and names reach it only after
//! [`super::names`] validated them. VMPal addresses every VM by name, so no bundle path is ever built here.

/// The CLI entry point. The plain `VMPal` app binary is GUI-only.
pub(crate) const VMPAL_CLI: &str =
    "/Applications/VMPal.app/Contents/Helpers/VMPalMachine.app/Contents/MacOS/VMPalMachine";

use std::time::Duration;

/// The guest port Conn Server listens on; the host forwards one of its own ports to it.
pub(crate) const GUEST_CONN_PORT: u16 = 3773;

/// One `vmpal` subcommand with its arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum VmpalCommand {
    /// `clone <template> --name <clone>`: a copy-on-write copy of a shut-down template, which is not changed.
    Clone { template: String, clone: String },
    /// `set <name> --network on --network-mode shared --forward <host_port>:3773`: NAT networking switched on and
    /// the Conn Server forward.
    Configure { name: String, host_port: u16 },
    /// `start <name> --background --wait`: headless, returning once the guest can run commands.
    Start { name: String },
    /// `delete <name> --force --permanently`: turns the VM off if it runs and deletes it for good.
    Delete { name: String },
    /// `list --json`.
    List,
    /// `status <name> --json`.
    Status { name: String },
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
            Self::Configure { name, host_port } => vec![
                "set".into(),
                name.clone(),
                "--network".into(),
                "on".into(),
                "--network-mode".into(),
                "shared".into(),
                "--forward".into(),
                format!("{host_port}:{GUEST_CONN_PORT}"),
            ],
            Self::Start { name } => vec![
                "start".into(),
                name.clone(),
                "--background".into(),
                "--wait".into(),
            ],
            Self::Delete { name } => vec![
                "delete".into(),
                name.clone(),
                "--force".into(),
                "--permanently".into(),
            ],
            Self::List => vec!["list".into(), "--json".into()],
            Self::Status { name } => vec!["status".into(), name.clone(), "--json".into()],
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
    argv.push(VMPAL_CLI.into());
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
                "41000:3773"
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
