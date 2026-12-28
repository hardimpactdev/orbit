//! The host's own lifecycle log (`--log-file`): one concise, UTC-timestamped line per event, so a
//! host that exits while its launcher no longer reads its output still leaves a record.
//!
//! - **Separate from `stderr`.** After `READY` the host's `stderr` goes to `/dev/null`
//!   ([`conn_web::host_process::detach_stdio_pipes`]) and stays there: Chromium's trace lines and
//!   helper processes never reach this file. Only the lines written here do.
//! - **Nothing private.** Lines carry pids, connection and page numbers, enum labels and error
//!   categories ([`ipc_error_summary`]), never URLs, script or CDP payloads, headers, cookies or
//!   tokens. The one free text, why a host stopped before `READY`
//!   ([`HostLog::startup_failed`]), is sanitized and bounded first.
//! - **Opening** ([`HostLog::open`]): after the host took its socket directory's lock, so two
//!   starting hosts never truncate each other's file. The file is opened close-on-exec (Chromium's
//!   processes never inherit it), never through a symlink, without blocking on a FIFO, appending,
//!   created `0600`. Then the open descriptor must be a regular file of this user's with one link
//!   and no group or other permission bits, else nothing is logged. A file past [`MAX_LOG_BYTES`]
//!   starts over.
//! - **Best effort.** A failed write is dropped; logging never stops or panics the host.

use conn_web::ipc::IpcError;
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{self, Write as _};
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::Path;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

/// The size past which the log starts over when the host opens it.
pub const MAX_LOG_BYTES: u64 = 256 * 1024;

/// The host's lifecycle log; [`HostLog::disabled`] writes nothing. Cheap to clone.
#[derive(Clone, Default)]
pub struct HostLog {
    file: Option<Arc<File>>,
}

impl fmt::Debug for HostLog {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostLog")
            .field("enabled", &self.is_enabled())
            .finish()
    }
}

impl HostLog {
    /// A log that writes nothing.
    #[must_use]
    pub fn disabled() -> Self {
        Self::default()
    }

    /// Opens the log at `path` (see the module docs). Call it while holding the socket
    /// directory's `HostLock`.
    ///
    /// # Errors
    ///
    /// The `open` error (a symlink fails with `ELOOP`), or an error saying which check the open
    /// file failed. Callers go on without a log.
    pub fn open(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        let meta = file.metadata()?;
        if !meta.file_type().is_file() {
            return Err(io::Error::other("the log is not a regular file"));
        }
        if meta.uid() != conn_web::ipc::own_euid() {
            return Err(io::Error::other("the log is owned by another user"));
        }
        if meta.nlink() != 1 {
            return Err(io::Error::other("the log has more than one link"));
        }
        if meta.mode() & 0o077 != 0 {
            return Err(io::Error::other("the log is readable by others"));
        }
        if meta.len() > MAX_LOG_BYTES {
            file.set_len(0)?;
        }
        Ok(Self {
            file: Some(Arc::new(file)),
        })
    }

    /// Whether lines are written.
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.file.is_some()
    }

    /// Appends `<UTC time> <event>` as one line, in one write. Errors are dropped.
    pub fn line(&self, event: fmt::Arguments<'_>) {
        let Some(file) = self.file.as_deref() else {
            return;
        };
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let mut line = utc_millis(now.as_secs(), now.subsec_millis());
        line.push(' ');
        line.push_str(&event.to_string().replace(['\n', '\r'], " "));
        line.push('\n');
        let mut file = file;
        let _ = file.write_all(line.as_bytes());
    }

    /// Records why the host stops before `READY`: one `startup_failed` line, with `why` reduced
    /// by [`conn_web::diagnostics::failure_reason`].
    pub fn startup_failed(&self, why: &str) {
        self.line(format_args!(
            "startup_failed reason={}",
            conn_web::diagnostics::failure_reason(why)
        ));
    }

    /// The open descriptor, for tests of its flags.
    #[cfg(test)]
    fn raw_fd(&self) -> Option<i32> {
        self.file.as_deref().map(std::os::fd::AsRawFd::as_raw_fd)
    }
}

/// A transport error's category, with nothing the peer sent and no path: `disconnected`,
/// `too_large`, `io_broken_pipe` and the like.
#[must_use]
pub fn ipc_error_summary(err: &IpcError) -> String {
    match err {
        IpcError::AlreadyRunning => "already_running".into(),
        IpcError::InsecureDirectory(_) => "insecure_location".into(),
        IpcError::PeerRejected(_) => "peer_rejected".into(),
        IpcError::TimedOut => "timed_out".into(),
        IpcError::Cancelled => "cancelled".into(),
        IpcError::Disconnected => "disconnected".into(),
        IpcError::Poisoned => "stream_poisoned".into(),
        IpcError::Malformed(_) => "malformed".into(),
        IpcError::Codec(conn_web_proto::CodecError::TooLarge(_)) => "too_large".into(),
        IpcError::Codec(_) => "codec".into(),
        IpcError::Handshake(reason) => format!("handshake_refused_{}", shutdown_label(*reason)),
        IpcError::PeerShutdown(reason) => format!("peer_shutdown_{}", shutdown_label(*reason)),
        IpcError::Ring(_) => "frame_ring".into(),
        IpcError::Io(err) => format!("io_{}", snake(&format!("{:?}", err.kind()))),
    }
}

/// A `SHUTDOWN` reason's wire label.
fn shutdown_label(reason: conn_web_proto::ShutdownReason) -> String {
    serde_json::to_value(reason)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_else(|| "unknown".into())
}

/// `BrokenPipe` -> `broken_pipe`.
fn snake(camel: &str) -> String {
    let mut out = String::with_capacity(camel.len() + 4);
    for (i, ch) in camel.chars().enumerate() {
        if ch.is_ascii_uppercase() {
            if i > 0 {
                out.push('_');
            }
            out.push(ch.to_ascii_lowercase());
        } else if ch.is_ascii_alphanumeric() {
            out.push(ch);
        }
    }
    out
}

/// `2026-12-19T10:36:49.041Z`.
fn utc_millis(unix_secs: u64, millis: u32) -> String {
    let (year, month, day) = civil_from_days(unix_secs / 86_400);
    let second = unix_secs % 86_400;
    let (hour, minute, second) = (second / 3_600, second % 3_600 / 60, second % 60);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

/// The proleptic Gregorian date of `days` since 1970-01-01 (Howard Hinnant's algorithm).
fn civil_from_days(days: u64) -> (u64, u64, u64) {
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    #[test]
    fn timestamps_are_utc_with_milliseconds() {
        assert_eq!(utc_millis(1_797_676_609, 41), "2026-12-19T10:36:49.041Z");
        assert_eq!(utc_millis(0, 999), "1970-01-01T00:00:00.999Z");
        assert_eq!(utc_millis(951_782_400, 0), "2000-02-29T00:00:00.000Z");
    }

    #[test]
    fn the_log_is_private_appended_and_one_line_per_event() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("cef-host.log");
        let log = HostLog::open(&path).expect("open");
        log.line(format_args!("starting pid=1"));
        log.line(format_args!("client_gone conn_id=1\nforged"));
        let text = std::fs::read_to_string(&path).expect("read");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2, "{text}");
        assert!(lines[0].ends_with("Z starting pid=1"), "{text}");
        assert!(lines[1].ends_with("client_gone conn_id=1 forged"), "{text}");
        let mode = std::fs::metadata(&path).expect("meta").permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        // Reopening appends.
        HostLog::open(&path)
            .expect("again")
            .line(format_args!("exiting"));
        assert_eq!(
            std::fs::read_to_string(&path)
                .expect("read")
                .lines()
                .count(),
            3
        );
    }

    #[test]
    fn a_startup_failure_is_one_sanitized_line() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("cef-host.log");
        let log = HostLog::open(&path).expect("open");
        log.startup_failed(
            "start CEF:\u{1b}[31m fetch https://user:hunter2@example.test/?sig=hunter2 failed, \
             access_token=hunter2\nCookie: a=hunter2\r\n{\"script\":\"hunter2()\"}",
        );
        let text = std::fs::read_to_string(&path).expect("read");
        assert_eq!(text.lines().count(), 1, "{text:?}");
        assert!(
            text.ends_with(
                "Z startup_failed reason=start CEF:[31m fetch [url] failed, [redacted]\n"
            ),
            "{text:?}"
        );
        assert!(!text.trim_end().contains(char::is_control), "{text:?}");
        log.startup_failed(&"long ".repeat(1000));
        let text = std::fs::read_to_string(&path).expect("read");
        assert_eq!(text.lines().count(), 2);
        assert!(text.lines().all(|line| line.len() < 300), "{text:?}");
    }

    #[test]
    fn the_log_is_close_on_exec() {
        let dir = tempfile::tempdir().expect("tempdir");
        let log = HostLog::open(&dir.path().join("cef-host.log")).expect("open");
        let fd = log.raw_fd().expect("fd");
        // macOS sh can reuse fd 10 for its own redirections after exec.
        // Probe the child's descriptor table directly, without a shell.
        let probe = |fd: i32| {
            std::process::Command::new("/bin/test")
                .arg("-e")
                .arg(format!("/dev/fd/{fd}"))
                .status()
                .expect("run /bin/test")
                .code()
        };
        assert_eq!(
            probe(libc::STDOUT_FILENO),
            Some(0),
            "the child sees its inherited stdout"
        );
        assert_eq!(probe(fd), Some(1), "the child must not inherit log fd {fd}");
    }

    #[test]
    fn a_large_log_starts_over_and_a_small_one_is_kept() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("cef-host.log");
        HostLog::open(&path).expect("create");
        std::fs::write(&path, vec![b'x'; 1024]).expect("small");
        HostLog::open(&path).expect("small");
        assert_eq!(std::fs::metadata(&path).expect("meta").len(), 1024);
        let big = usize::try_from(MAX_LOG_BYTES).expect("size") + 1;
        std::fs::write(&path, vec![b'x'; big]).expect("big");
        let log = HostLog::open(&path).expect("big");
        assert_eq!(
            std::fs::metadata(&path).expect("meta").len(),
            0,
            "truncated"
        );
        log.line(format_args!("starting"));
        assert!(
            std::fs::read_to_string(&path)
                .expect("read")
                .ends_with("starting\n")
        );
    }

    #[test]
    fn symlinks_hard_links_and_open_modes_are_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("target.log");
        std::fs::write(&target, b"keep").expect("target");
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).expect("chmod");

        let link = dir.path().join("symlink.log");
        std::os::unix::fs::symlink(&target, &link).expect("symlink");
        assert!(HostLog::open(&link).is_err(), "a symlink is never followed");

        let hard = dir.path().join("hard.log");
        std::fs::hard_link(&target, &hard).expect("hard link");
        assert!(HostLog::open(&hard).is_err(), "a hard link is refused");
        std::fs::remove_file(&hard).expect("unlink");

        let open = dir.path().join("open.log");
        std::fs::write(&open, b"").expect("open");
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o644)).expect("chmod");
        assert!(
            HostLog::open(&open).is_err(),
            "group/other bits are refused"
        );

        let fifo_dir = dir.path().join("dir.log");
        std::fs::create_dir(&fifo_dir).expect("dir");
        assert!(HostLog::open(&fifo_dir).is_err(), "a directory is refused");

        assert_eq!(std::fs::read(&target).expect("read"), b"keep", "untouched");
        // A refused log writes nothing and never panics.
        HostLog::disabled().line(format_args!("starting"));
    }

    #[test]
    fn transport_errors_become_categories_without_detail() {
        assert_eq!(ipc_error_summary(&IpcError::Disconnected), "disconnected");
        assert_eq!(
            ipc_error_summary(&IpcError::Codec(conn_web_proto::CodecError::TooLarge(9))),
            "too_large"
        );
        assert_eq!(
            ipc_error_summary(&IpcError::InsecureDirectory("/secret/path".into())),
            "insecure_location"
        );
        assert_eq!(
            ipc_error_summary(&IpcError::Io(io::ErrorKind::BrokenPipe.into())),
            "io_broken_pipe"
        );
        assert_eq!(
            ipc_error_summary(&IpcError::PeerShutdown(
                conn_web_proto::ShutdownReason::HostExiting
            )),
            "peer_shutdown_host_exiting"
        );
    }
}
