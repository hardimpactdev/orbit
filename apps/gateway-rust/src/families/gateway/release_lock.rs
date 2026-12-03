//! Share the admission and step locks with Gateway release workers.
use std::{
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, Read},
    os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Component, Path},
};

use laravel::axum::http::StatusCode;
use serde_json::Value;

use crate::activity_http::{Answer, error};

pub(super) fn acquire(home: &Path) -> Result<File, Answer> {
    let path = home.join("gateway-release.lock");
    let step = home.join("gateway-release-step.lock");
    let unavailable = |_| {
        error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "gateway.release_lock_unavailable",
            &format!(
                "The Gateway release lock [{}] cannot be opened.",
                path.display()
            ),
            Value::Null,
        )
    };
    let admission = private_file(&path).map_err(unavailable)?;
    let mut previous_step = private_file(&step).map_err(unavailable)?;
    lock(
        &admission,
        "Another Gateway release step is running. Wait for it to finish.",
        unavailable,
    )?;
    let running = "A command from an earlier release step still runs, such as a migration whose release process died. Wait for it to finish.";
    lock(&previous_step, running, unavailable)?;
    if step_running(&mut previous_step, Path::new("/sys/fs/cgroup")).map_err(unavailable)? {
        return Err(busy(running));
    }
    Ok(admission)
}

fn private_file(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    let named = fs::symlink_metadata(path)?;
    if !metadata.is_file()
        || metadata.mode() & 0o7777 != 0o600
        || metadata.uid() != crate::unix_descriptor::owner()
        || (metadata.dev(), metadata.ino()) != (named.dev(), named.ino())
    {
        return Err(io::Error::other("invalid release lock file"));
    }
    Ok(file)
}

fn lock(
    file: &File,
    message: &str,
    unavailable: impl FnOnce(io::Error) -> Answer,
) -> Result<(), Answer> {
    match file.try_lock() {
        Ok(()) => Ok(()),
        Err(TryLockError::WouldBlock) => Err(busy(message)),
        Err(TryLockError::Error(error)) => Err(unavailable(error)),
    }
}

fn busy(message: &str) -> Answer {
    error(
        StatusCode::CONFLICT,
        "gateway.release_in_progress",
        message,
        Value::Null,
    )
}

fn step_running(file: &mut File, cgroups: &Path) -> io::Result<bool> {
    let mut record = String::new();
    file.take(4098).read_to_string(&mut record)?;
    if record.is_empty() {
        return Ok(false);
    }
    let raw = record
        .strip_suffix('\n')
        .ok_or_else(|| io::Error::other("invalid release step"))?;
    let group = Path::new(raw);
    let name = group
        .file_name()
        .and_then(|part| part.to_str())
        .unwrap_or_default();
    if raw.len() > 4096
        || !group.is_absolute()
        || raw
            .split('/')
            .skip(1)
            .any(|part| matches!(part, "" | "." | ".."))
        || group
            .as_os_str()
            .as_bytes()
            .iter()
            .any(u8::is_ascii_control)
        || !name
            .strip_prefix("orbit-command-")
            .and_then(|name| name.strip_suffix(".service"))
            .is_some_and(|id| !id.is_empty())
    {
        return Err(io::Error::other("invalid release step"));
    }
    let relative = group.strip_prefix("/").map_err(io::Error::other)?;
    if relative
        .components()
        .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err(io::Error::other("invalid release step"));
    }
    let events = match fs::read_to_string(cgroups.join(relative).join("cgroup.events")) {
        Ok(events) => events,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    match events
        .lines()
        .find(|line| matches!(*line, "populated 0" | "populated 1"))
    {
        Some("populated 1") => Ok(true),
        Some("populated 0") => Ok(false),
        _ => Err(io::Error::other("invalid release step cgroup state")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn refuses_a_second_writer_and_an_untrusted_lock() {
        let home = tempfile::tempdir().unwrap();
        let held = acquire(home.path()).unwrap();
        assert_eq!(acquire(home.path()).unwrap_err().0, StatusCode::CONFLICT);
        drop(held);
        let lock = home.path().join("gateway-release.lock");
        fs::remove_file(&lock).unwrap();
        symlink(home.path().join("gateway-release-step.lock"), &lock).unwrap();
        assert_eq!(
            acquire(home.path()).unwrap_err().0,
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }
}
