//! Fixed argv vectors for the bundled `VMPalMachine --cli`, run as `primary_user` through `launchctl asuser`.
//!
//! Nothing here goes through a shell: every element is its own argument, and names reach it only after
//! [`super::names`] validated them.

use std::path::PathBuf;

/// The CLI entry point. The plain `VMPal` app binary is GUI-only.
pub(crate) const VMPAL_CLI: &str =
    "/Applications/VMPal.app/Contents/Helpers/VMPalMachine.app/Contents/MacOS/VMPalMachine";

/// Where the Project's templates live: `<templates>/<name>.vmpal`.
pub(crate) const TEMPLATES_DIR: &str = "/Volumes/Data/mac-templates";

/// Where task clones live: `<clones>/orbit-task-<id>.vmpal`, on the templates' APFS volume so a clone is
/// copy-on-write.
pub(crate) const CLONES_DIR: &str = "/Volumes/Data/mac-vms";

/// The guest port Conn Server listens on; the host forwards one of its own ports to it.
pub(crate) const GUEST_CONN_PORT: u16 = 3773;

/// One `vmpal` subcommand with its arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum VmpalCommand {
    /// `clone <template bundle> <clone bundle>`: an APFS copy-on-write copy; the template is not changed.
    Clone { template: PathBuf, clone: PathBuf },
    /// `set <name> --network shared --forward <host_port>:3773`: NAT networking and the Conn Server forward.
    Configure { name: String, host_port: u16 },
    /// `start <name> --background --wait`: headless, returning once the guest answers.
    Start { name: String },
    /// `stop <name> --force`.
    Stop { name: String },
    /// `list --json`.
    List,
    /// `status <name> --json`.
    Status { name: String },
}

impl VmpalCommand {
    /// The arguments after `--cli`.
    pub(crate) fn args(&self) -> Vec<String> {
        let path = |p: &PathBuf| p.to_string_lossy().into_owned();
        match self {
            Self::Clone { template, clone } => {
                vec!["clone".into(), path(template), path(clone)]
            }
            Self::Configure { name, host_port } => vec![
                "set".into(),
                name.clone(),
                "--network".into(),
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
            Self::Stop { name } => vec!["stop".into(), name.clone(), "--force".into()],
            Self::List => vec!["list".into(), "--json".into()],
            Self::Status { name } => vec!["status".into(), name.clone(), "--json".into()],
        }
    }
}

/// The full argv of `command`.
///
/// With `run_as` (the root LaunchDaemon) it enters the user's GUI session with `launchctl asuser <uid>` and drops to
/// that user with `sudo -H -u #<uid>`, the way `macos::host` runs every user command: the VM then lives in the
/// user's VMPal library and its bundle belongs to the user. Without it (a developer's own run) the CLI runs directly.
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

/// The bundle of template `name`. `name` must be validated.
pub(crate) fn template_bundle(name: &str) -> PathBuf {
    PathBuf::from(TEMPLATES_DIR).join(format!("{name}.vmpal"))
}

/// The bundle of clone `name`. `name` must be a clone name.
pub(crate) fn clone_bundle(name: &str) -> PathBuf {
    PathBuf::from(CLONES_DIR).join(format!("{name}.vmpal"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHARED_FORWARD: [&str; 4] = ["--network", "shared", "--forward", "41000:3773"];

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

    #[test]
    fn subcommands_are_fixed_argument_vectors() {
        let configure = VmpalCommand::Configure {
            name: "orbit-task-7".into(),
            host_port: 41000,
        }
        .args();
        assert_eq!(configure[..2], ["set", "orbit-task-7"]);
        assert_eq!(configure[2..], SHARED_FORWARD);
        assert_eq!(
            VmpalCommand::Stop { name: "x".into() }.args(),
            ["stop", "x", "--force"]
        );
        assert_eq!(
            VmpalCommand::Status { name: "x".into() }.args(),
            ["status", "x", "--json"]
        );
        let clone = VmpalCommand::Clone {
            template: template_bundle("mac-base"),
            clone: clone_bundle("orbit-task-7"),
        }
        .args();
        assert_eq!(
            clone,
            [
                "clone",
                "/Volumes/Data/mac-templates/mac-base.vmpal",
                "/Volumes/Data/mac-vms/orbit-task-7.vmpal"
            ]
        );
    }

    #[test]
    fn a_hostile_looking_name_stays_one_argument() {
        // Validation refuses such names earlier; the vector still never splits or interprets them.
        let argv = argv(
            None,
            &VmpalCommand::Stop {
                name: "a b; rm -rf /".into(),
            },
        );
        assert_eq!(argv.len(), 5);
        assert_eq!(argv[3], "a b; rm -rf /");
    }
}
