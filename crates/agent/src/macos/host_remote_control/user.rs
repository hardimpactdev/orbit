//! All operations in a user-writable home run after dropping privileges.
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use orbit_proto::{
    host_link::Identity,
    macos_signing::{ApprovedBundle, ApprovedHelper},
};
use serde::{Deserialize, Serialize};
use std::{
    fs, io,
    path::{Path, PathBuf},
};

#[derive(Serialize, Deserialize)]
pub(super) enum Job {
    Install { identity: Identity, bundle: PathBuf },
    Remove,
}

impl Job {
    pub(super) fn apply(
        &self,
        home: &Path,
        uid: u32,
        mut run: impl FnMut(&Path, &[&str]) -> io::Result<()>,
    ) -> io::Result<()> {
        let dir = home.join(".orbit/remote-control");
        let node = dir.join("node.json");
        match self {
            Self::Install { identity, bundle } => {
                orbit_atomic_file::publish_file(
                    &dir.join("hub.pub"),
                    URL_SAFE_NO_PAD.encode(identity.hub_key).as_bytes(),
                    0o600,
                )?;
                orbit_atomic_file::publish_file(
                    &node,
                    &serde_json::to_vec(&identity.target)?,
                    0o600,
                )?;
                // install bootouts and bootstraps both jobs, including on an update.
                run(
                    &bundle.join(ApprovedBundle::RemoteControl.main_executable_path()),
                    &["install", "--host"],
                )
            }
            Self::Remove => {
                let mut result = remove(&node);
                for label in [
                    ApprovedBundle::RemoteControl.bundle_id(),
                    ApprovedHelper::RemoteControlHelper.identifier(),
                ] {
                    let service = format!("gui/{uid}/{label}");
                    result = result.and(run(Path::new("/bin/launchctl"), &["bootout", &service]));
                    result = result.and(remove(
                        &home.join(format!("Library/LaunchAgents/{label}.plist")),
                    ));
                }
                result
            }
        }
    }
}

fn remove(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn user_main() -> anyhow::Result<std::process::ExitCode> {
    let uid = super::super::host::effective_uid();
    anyhow::ensure!(
        uid != 0,
        "Remote Control setup requires an unprivileged user"
    );
    let home =
        PathBuf::from(std::env::var_os("HOME").ok_or_else(|| io::Error::other("missing HOME"))?);
    anyhow::ensure!(home.is_absolute(), "invalid HOME");
    let job: Job = serde_json::from_reader(io::stdin().lock())?;
    job.apply(&home, uid, |tool, args| {
        let status = std::process::Command::new(tool).args(args).status()?;
        if status.success() || (args[0] == "bootout" && status.code() == Some(libc::ESRCH)) {
            Ok(())
        } else {
            Err(io::Error::other("Remote Control LaunchAgent setup failed"))
        }
    })?;
    Ok(std::process::ExitCode::SUCCESS)
}

#[cfg(target_os = "macos")]
pub(super) fn execute(uid: u32, job: &Job) -> io::Result<()> {
    run_as_user(
        uid,
        "--remote-control-user",
        &serde_json::to_vec(job)?,
        matches!(job, Job::Remove),
    )
}

/// Runs this binary's `mode` as `uid` in their login session, with `input` on standard input. Screen and the device
/// tools set up the console user's session through it.
#[cfg(target_os = "macos")]
pub(in crate::macos) fn run_as_user(
    uid: u32,
    mode: &str,
    input: &[u8],
    cleanup: bool,
) -> io::Result<()> {
    use super::super::{app_sign, host};
    use std::{
        io::Write,
        process::{Command, Stdio},
    };
    let account = host::account_by_uid(uid).map_err(io::Error::other)?;
    let home = PathBuf::from(account.home());
    let user = app_sign::SigningUser {
        name: account.name,
        uid,
        gid: account.gid,
        home,
    };
    let exe = std::env::current_exe()?;
    let argv = app_sign::build_tool_argv(
        &user,
        Path::new("/tmp"),
        exe.to_str().ok_or(io::ErrorKind::InvalidInput)?,
        &[mode],
    );
    // Cleanup must work after logout, when the GUI bootstrap domain is already gone.
    let offset = if cleanup && host::console_uid() != Some(uid) {
        3
    } else {
        0
    };
    let mut child = Command::new(&argv[offset])
        .args(&argv[offset + 1..])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()?;
    let written = child
        .stdin
        .take()
        .ok_or(io::ErrorKind::BrokenPipe)?
        .write_all(input);
    let status = child.wait()?;
    written?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other("console setup failed"))
    }
}
