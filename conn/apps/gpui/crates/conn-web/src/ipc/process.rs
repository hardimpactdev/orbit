//! A process's incarnation: its pid with its start time, so a reused pid is told apart.

/// One run of a process: its pid and its start time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ProcessIncarnation {
    /// The process id.
    pub pid: u32,
    /// When the process started, in microseconds since the Unix epoch.
    pub start_time_us: u64,
}

/// The incarnation of the running process `pid`, from `proc_pidinfo(PROC_PIDTBSDINFO)`; `None`
/// when no such process runs or it can't be read.
#[cfg(target_os = "macos")]
#[must_use]
pub fn process_incarnation(pid: u32) -> Option<ProcessIncarnation> {
    let raw_pid = libc::c_int::try_from(pid).ok()?;
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    let size = libc::c_int::try_from(std::mem::size_of::<libc::proc_bsdinfo>()).ok()?;
    // SAFETY: `info` is a writable buffer of exactly `size` bytes for a `proc_bsdinfo`, which is
    // what `PROC_PIDTBSDINFO` fills; the call writes at most `size` bytes and returns how many.
    let written = unsafe {
        libc::proc_pidinfo(
            raw_pid,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if written != size {
        return None;
    }
    // SAFETY: the call above filled all `size` bytes of the zero-initialized buffer.
    let info = unsafe { info.assume_init() };
    if info.pbi_pid != pid {
        return None;
    }
    Some(ProcessIncarnation {
        pid,
        start_time_us: info
            .pbi_start_tvsec
            .saturating_mul(1_000_000)
            .saturating_add(info.pbi_start_tvusec),
    })
}

/// Elsewhere there is no `proc_pidinfo`: no incarnation is known.
#[cfg(not(target_os = "macos"))]
#[must_use]
pub fn process_incarnation(_pid: u32) -> Option<ProcessIncarnation> {
    None
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    #[test]
    fn this_process_has_a_stable_incarnation_and_a_dead_pid_has_none() {
        let pid = std::process::id();
        let first = process_incarnation(pid).expect("this process");
        assert_eq!(first.pid, pid);
        assert!(first.start_time_us > 0);
        assert_eq!(process_incarnation(pid), Some(first), "stable");

        let spawn = crate::spawn::TEST_SPAWNS.read().expect("spawn barrier");
        let mut child = std::process::Command::new("/usr/bin/true")
            .spawn()
            .expect("spawn");
        drop(spawn);
        let child_pid = child.id();
        child.wait().expect("reap");
        assert_eq!(process_incarnation(child_pid), None, "reaped");
    }
}
