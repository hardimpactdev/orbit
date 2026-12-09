//! Runs the shared Schedule installer against the Node's systemd manager.

use std::{
    fs,
    io::{self, Write as _},
    os::unix::fs::{MetadataExt as _, PermissionsExt as _, fchown},
    path::Path,
    sync::{Mutex, MutexGuard, PoisonError},
};

use orbit_host::{NodeSystem, System as _, UnitEnsure, UnitState, unit_ensure};

use super::{Guest, ScheduleError, Target, failed, guest::Meta, spec::ExecutionContext};

pub(super) struct Host;

static HELD: Mutex<()> = Mutex::new(());

pub(super) fn hold() -> MutexGuard<'static, ()> {
    HELD.lock().unwrap_or_else(PoisonError::into_inner)
}

fn prefix(prefix: &str) -> String {
    format!("{prefix}-node")
}

pub(super) fn target(prefix: &str) -> Target<Host> {
    Target {
        guest: Host,
        prefix: self::prefix(prefix),
        uid: 0,
        gid: 0,
    }
}

pub(super) fn context(user: &str, directory: &str) -> Result<ExecutionContext, ScheduleError> {
    if !orbit_proto::is_login_user(user) {
        return Err(failed("execution-context"));
    }
    let account = crate::executor::accounts::user(user)
        .ok()
        .flatten()
        .filter(|account| account.uid != 0)
        .ok_or(ScheduleError::TargetUnavailable {})?;
    let context = ExecutionContext {
        user: user.into(),
        group: account.gid.to_string(),
        home: account.home,
        working_directory: directory.into(),
        shell: "/bin/sh".into(),
        login_shell: false,
    };
    context.validate()?;
    Ok(context)
}

fn args(program: &str, arguments: &[&str]) -> Vec<String> {
    std::iter::once(program)
        .chain(arguments.iter().copied())
        .map(str::to_owned)
        .collect()
}

fn missing<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

impl Guest for Host {
    fn container_reporter(&self) -> bool {
        false
    }

    fn meta(&mut self, path: &str) -> io::Result<Option<Meta>> {
        Ok(missing(fs::symlink_metadata(path))?.map(|meta| Meta {
            regular: meta.is_file(),
            directory: meta.is_dir(),
            uid: meta.uid(),
            gid: meta.gid(),
            mode: meta.mode(),
        }))
    }

    fn read(&mut self, path: &str) -> io::Result<String> {
        fs::read_to_string(path)
    }

    fn write(
        &mut self,
        path: &str,
        content: &str,
        uid: u32,
        gid: u32,
        mode: u32,
    ) -> io::Result<()> {
        let path = Path::new(path);
        let parent = path
            .parent()
            .ok_or_else(|| io::Error::other("Schedule file needs a parent"))?;
        let mut temp = tempfile::NamedTempFile::new_in(parent)?;
        temp.write_all(content.as_bytes())?;
        fchown(temp.as_file(), Some(uid), Some(gid))?;
        temp.as_file()
            .set_permissions(fs::Permissions::from_mode(mode))?;
        temp.persist(path)?;
        Ok(())
    }

    fn rename(&mut self, from: &str, to: &str) -> io::Result<()> {
        fs::rename(from, to)
    }

    fn remove(&mut self, path: &str) -> io::Result<()> {
        missing(fs::remove_file(path)).map(|_| ())
    }

    fn make_dirs(&mut self, path: &str) -> io::Result<()> {
        // Both Schedule directories are immediate children of the checked root-owned directory.
        if missing(fs::symlink_metadata(path))?.is_none() {
            fs::create_dir(path)?;
        }
        let meta = fs::symlink_metadata(path)?;
        if !meta.is_dir() || meta.uid() != 0 || meta.mode() & 0o022 != 0 {
            return Err(io::Error::other("Schedule directory is not owned by root"));
        }
        Ok(())
    }

    fn make_dir(&mut self, path: &str) -> io::Result<()> {
        fs::create_dir(path)
    }

    fn chmod(&mut self, path: &str, mode: u32) -> io::Result<()> {
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
    }

    fn list(&mut self, path: &str) -> io::Result<Vec<String>> {
        let Some(entries) = missing(fs::read_dir(path))? else {
            return Ok(Vec::new());
        };
        entries
            .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
            .collect()
    }

    fn group_id(&mut self, name: &str) -> Option<u32> {
        name.parse().ok()
    }

    fn runnable(&mut self, user: &str, directory: &str) -> bool {
        fs::metadata(directory).is_ok_and(|meta| meta.is_dir())
            && NodeSystem
                .run(
                    10,
                    &args(
                        "/usr/sbin/runuser",
                        &["-u", user, "--", "/usr/bin/test", "-x", directory],
                    ),
                )
                .is_ok()
    }

    fn systemctl(&mut self, arguments: &[&str]) -> bool {
        NodeSystem
            .run(30, &args("/usr/bin/systemctl", arguments))
            .is_ok()
    }

    fn unit_state(&mut self, query: &str, unit: &str) -> String {
        NodeSystem
            .status_input(10, &args("/usr/bin/systemctl", &[query, "--", unit]), None)
            .map(|(_, text)| String::from_utf8_lossy(&text).trim().to_owned())
            .unwrap_or_default()
    }

    fn analyze(&mut self, arguments: &[&str]) -> bool {
        NodeSystem
            .run(30, &args("/usr/bin/systemd-analyze", arguments))
            .is_ok()
    }

    fn settle(&mut self, timer: &str, enabled: bool) -> bool {
        unit_ensure(
            &NodeSystem,
            &UnitEnsure {
                unit: timer.to_owned(),
                enabled,
                state: if enabled {
                    UnitState::Running
                } else {
                    UnitState::Stopped
                },
                budget_ms: 30_000,
            },
        )
        .is_ok()
    }

    fn handoff(&mut self, paths: &super::Paths) -> Result<(), ScheduleError> {
        if !self.settle(&paths.timer_unit, false) {
            return Err(failed("quiesce"));
        }
        match self.unit_state("is-active", &paths.service_unit).as_str() {
            "inactive" | "failed" | "unknown" => Ok(()),
            "" => Err(failed("inspect-service")),
            _ => Err(ScheduleError::Busy {}),
        }
    }

    fn quiesce(
        &mut self,
        paths: &super::Paths,
        timer_present: bool,
        cascade: bool,
    ) -> Result<(), ScheduleError> {
        let timer = &paths.timer_unit;
        let enabled = self.unit_state("is-enabled", timer) == "enabled";
        let active = self.unit_state("is-active", timer) == "active";
        if timer_present && !self.settle(timer, false) {
            return Err(failed("remove"));
        }
        if cascade {
            return Ok(());
        }
        let error = match self.unit_state("is-active", &paths.service_unit).as_str() {
            "inactive" | "failed" | "unknown" => return Ok(()),
            "" => failed("inspect-service"),
            _ => ScheduleError::Busy {},
        };
        if timer_present && !self.restore_state(timer, Some((enabled, active))) {
            return Err(ScheduleError::RollbackFailed {});
        }
        Err(error)
    }

    fn journal(&mut self, unit: &str, lines: usize, max_bytes: usize) -> io::Result<Vec<u8>> {
        use crate::executor::processes::journal;
        journal::read_newest_with(
            std::process::Command::new(journal::JOURNALCTL),
            unit,
            lines,
            max_bytes,
        )
    }
}

/// Collects completed Node Schedule runs through file notifications, including runs saved while the agent was down.
pub(crate) async fn watch_runs(
    settings: crate::executor::roles::Settings,
    queued: std::sync::Arc<tokio::sync::Notify>,
) -> anyhow::Result<()> {
    use rustix::fs::inotify::{self, CreateFlags, WatchFlags};
    use std::{mem::MaybeUninit, os::unix::fs::DirBuilderExt as _};
    use tokio::io::unix::AsyncFd;

    let prefix = prefix(&settings.prefix);
    let incoming = super::runs::folder(&prefix);
    let held = super::runs::held_folder(&prefix);
    for path in [&incoming, &held] {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)?;
        let meta = fs::symlink_metadata(path)?;
        anyhow::ensure!(
            meta.is_dir() && meta.uid() == 0 && meta.mode() & 0o077 == 0,
            "unsafe Node Schedule run directory"
        );
    }
    let watch = inotify::init(CreateFlags::NONBLOCK | CreateFlags::CLOEXEC)?;
    inotify::add_watch(
        &watch,
        incoming.as_str(),
        WatchFlags::MOVED_TO | WatchFlags::DELETE_SELF | WatchFlags::MOVE_SELF,
    )?;
    // SAFETY: AsyncFd owns this descriptor until the watch ends. Nobody else can close it.
    let fd = unsafe { AsyncFd::register_with_interest(watch, tokio::io::Interest::READABLE) }?;

    let settings = std::sync::Arc::new(settings);
    loop {
        let read = std::sync::Arc::clone(&settings);
        let (prefix, incoming, held) = (prefix.clone(), incoming.clone(), held.clone());
        let notified = std::sync::Arc::clone(&queued);
        tokio::task::spawn_blocking(move || {
            let result = collect_runs(&read, &prefix, Path::new(&incoming), Path::new(&held));
            // Processing can queue a report before a later file fails.
            notified.notify_one();
            result
        })
        .await??;
        let mut ready = fd.readable().await?;
        let mut storage = [MaybeUninit::uninit(); 4096];
        let mut reader = inotify::Reader::new(fd.get_ref(), &mut storage);
        loop {
            match reader.next() {
                Ok(event)
                    if event.events().intersects(
                        inotify::ReadFlags::DELETE_SELF | inotify::ReadFlags::MOVE_SELF,
                    ) =>
                {
                    anyhow::bail!("Node Schedule run directory moved");
                }
                Ok(_) => {}
                Err(rustix::io::Errno::AGAIN) => break,
                Err(error) => return Err(error.into()),
            }
        }
        ready.clear_ready();
    }
}

fn collect_runs(
    settings: &crate::executor::roles::Settings,
    prefix: &str,
    incoming: &Path,
    held: &Path,
) -> anyhow::Result<()> {
    let _hold = hold();
    for file in fs::read_dir(incoming)? {
        let file = file?;
        if file.file_name().to_str().is_some_and(super::spec::valid_id)
            && file.file_type()?.is_file()
        {
            missing(fs::rename(file.path(), held.join(file.file_name())))?;
        }
    }
    for file in fs::read_dir(held)? {
        let file = file?;
        let name = file.file_name();
        let Some(id) = name.to_str().filter(|id| super::spec::valid_id(id)) else {
            continue;
        };
        if !file.file_type()?.is_file() {
            continue;
        }
        let unit = format!("{}{id}.timer", super::unit_prefix(prefix));
        let enabled = Host.unit_state("is-enabled", &unit);
        let active = Host.unit_state("is-active", &unit);
        let record = fs::read_to_string(file.path())?;
        let known = |field: &str| {
            if field.is_empty() {
                "-".to_owned()
            } else {
                field.to_owned()
            }
        };
        super::runs::enqueue_host(settings, id, &record, &known(&enabled), &known(&active))
            .map_err(anyhow::Error::msg)?;
        fs::remove_file(file.path())?;
    }
    Ok(())
}
