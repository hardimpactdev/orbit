//! Fixed argv vectors for the bundled `VMPalMachine --cli`, run as `primary_user` through `launchctl asuser`.
//!
//! Nothing here goes through a shell: every element is its own argument, and names reach it only after
//! [`super::names`] validated them. VMPal addresses every VM by name, so no bundle path is ever built here.

/// The CLI entry point. The plain `VMPal` app binary is GUI-only.
pub(crate) const VMPAL_CLI: &str =
    "/Applications/VMPal.app/Contents/Helpers/VMPalMachine.app/Contents/MacOS/VMPalMachine";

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
    /// `exec <name> -- <argv...>`: one program run in the running guest, its output captured. `argv` carries no
    /// secret: it lands in the host's process list.
    Exec { name: String, argv: Vec<String> },
    /// `cp <host_path> <name>:<guest_path>`: a host file into the running guest. `guest_path` is relative to the
    /// guest account's home.
    CopyIn {
        name: String,
        host_path: String,
        guest_path: String,
    },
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
            Self::Exec { name, argv } => ["exec", name, "--"]
                .into_iter()
                .map(str::to_owned)
                .chain(argv.iter().cloned())
                .collect(),
            Self::CopyIn {
                name,
                host_path,
                guest_path,
            } => vec![
                "cp".into(),
                host_path.clone(),
                format!("{name}:{guest_path}"),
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

    #[test]
    fn exec_passes_the_program_after_a_separator_so_no_argument_is_read_as_a_flag() {
        assert_eq!(
            VmpalCommand::Exec {
                name: "orbit-task-7".into(),
                argv: vec!["/bin/cat".into(), "--version".into()],
            }
            .args(),
            ["exec", "orbit-task-7", "--", "/bin/cat", "--version"]
        );
    }

    #[test]
    fn copy_in_is_a_fixed_argument_vector_run_as_the_primary_user() {
        let copy = VmpalCommand::CopyIn {
            name: "orbit-task-7".into(),
            host_path: "/tmp/stage".into(),
            guest_path: ".config/orbit/model.env".into(),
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
