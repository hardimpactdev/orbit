//! The service's own lifecycle log (`--log-file`): one concise, UTC-timestamped line per event,
//! so a service whose launcher no longer reads its output (its `stderr` goes to `/dev/null` after
//! `READY`) still leaves a record of why a shell went away.
//!
//! - **Events.** `starting`, `shell_attached`, `shell_lost` (with a [`LostReason`] and an
//!   [`ErrorCategory`]), `session_expired` and `exiting`.
//! - **Nothing private.** Every line is built from pids, generation and session numbers and the
//!   fixed labels of [`LostReason`], [`ErrorCategory`] and the exit reason: never a URL, token,
//!   header, body, path or the text of an error.
//! - **Opening** ([`ServiceLog::open`]): after the service took its socket directory's
//!   `HostLock`, so two starting services never truncate each other's file. The file is opened
//!   close-on-exec (MCP servers never inherit it), never through a symlink, without blocking on a
//!   FIFO, appending, created `0600`; its folder is never created. Then the open descriptor must
//!   be a regular file of this user's with one link and no group or other permission bits, else
//!   nothing is logged. A file past [`MAX_LOG_BYTES`] (by `fstat`) starts over.
//! - **Best effort.** A failed write is dropped; logging never stops or panics the service.

use conn_web::ipc::IpcError;
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{self, Write as _};
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::Path;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

/// The size past which the log starts over when the service opens it.
pub const MAX_LOG_BYTES: u64 = 256 * 1024;

/// Why the service let a shell go.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LostReason {
    /// Its reader ended: the shell disconnected or sent something malformed.
    ReaderEnded,
    /// Its writer failed or ran out of time.
    WriterFailed,
    /// Its outbound queue was full: it did not read.
    QueueFull,
    /// Another shell connected.
    Superseded,
}

impl LostReason {
    /// The fixed label a log line carries.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::ReaderEnded => "reader_ended",
            Self::WriterFailed => "writer_failed",
            Self::QueueFull => "queue_full",
            Self::Superseded => "superseded",
        }
    }
}

/// A failure, reduced to a fixed category that carries nothing the peer sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorCategory {
    /// No error: the shell was let go deliberately.
    None,
    /// The peer closed the connection.
    Disconnected,
    /// A frame was cut mid-way earlier, on this or the other half.
    StreamPoisoned,
    /// A deadline passed.
    TimedOut,
    /// A wait was cancelled.
    Cancelled,
    /// An ill-formed frame.
    Malformed,
    /// A message that could not be encoded or decoded.
    Codec,
    /// An operating-system error.
    Io,
    /// Anything else.
    Other,
}

impl ErrorCategory {
    /// The category of a transport error.
    #[must_use]
    pub const fn of_ipc(err: &IpcError) -> Self {
        match err {
            IpcError::Disconnected => Self::Disconnected,
            IpcError::Poisoned => Self::StreamPoisoned,
            IpcError::TimedOut => Self::TimedOut,
            IpcError::Cancelled => Self::Cancelled,
            IpcError::Malformed(_) => Self::Malformed,
            IpcError::Codec(_) => Self::Codec,
            IpcError::Io(_) => Self::Io,
            _ => Self::Other,
        }
    }

    /// The fixed label a log line carries.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Disconnected => "disconnected",
            Self::StreamPoisoned => "stream_poisoned",
            Self::TimedOut => "timed_out",
            Self::Cancelled => "cancelled",
            Self::Malformed => "malformed",
            Self::Codec => "codec",
            Self::Io => "io",
            Self::Other => "other",
        }
    }
}

/// The service's lifecycle log; [`ServiceLog::disabled`] writes nothing. Cheap to clone.
#[derive(Clone, Default)]
pub struct ServiceLog {
    file: Option<Arc<File>>,
}

impl fmt::Debug for ServiceLog {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServiceLog")
            .field("enabled", &self.is_enabled())
            .finish()
    }
}

impl ServiceLog {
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
    /// The `open` error (a symlink fails with `ELOOP`, a missing folder with `ENOENT`), or an
    /// error saying which check the open file failed. Callers go on without a log.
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

    /// `starting pid=<pid> channel=<channel>`.
    pub fn starting(&self, channel: &'static str) {
        self.line(format_args!(
            "starting pid={} channel={channel}",
            std::process::id()
        ));
    }

    /// `shell_attached generation=<n> shell_pid=<pid>`.
    pub fn shell_attached(&self, generation: u64, shell_pid: i32) {
        self.line(format_args!(
            "shell_attached generation={generation} shell_pid={shell_pid}"
        ));
    }

    /// `shell_lost generation=<n> reason=<reason> error=<category>`.
    pub fn shell_lost(&self, generation: u64, reason: LostReason, error: ErrorCategory) {
        self.line(format_args!(
            "shell_lost generation={generation} reason={} error={}",
            reason.label(),
            error.label()
        ));
    }

    /// `session_expired session_id=<n>`.
    pub fn session_expired(&self, session_id: u64) {
        self.line(format_args!("session_expired session_id={session_id}"));
    }

    /// `exiting reason=<label>`, the label one of the service's fixed exit reasons.
    pub fn exiting(&self, reason: &'static str) {
        self.line(format_args!("exiting reason={reason}"));
    }

    /// Appends `<UTC time> <event>` as one line, in one write. Errors are dropped.
    fn line(&self, event: fmt::Arguments<'_>) {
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
        assert_eq!(utc_millis(951_782_400, 0), "2000-02-29T00:00:00.000Z");
    }

    #[test]
    fn lines_carry_only_fixed_labels_and_numbers() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("panel-service.log");
        let log = ServiceLog::open(&path).expect("open");
        log.starting("dev");
        log.shell_attached(2, 77);
        log.shell_lost(2, LostReason::QueueFull, ErrorCategory::None);
        log.shell_lost(
            3,
            LostReason::ReaderEnded,
            ErrorCategory::of_ipc(&IpcError::Malformed("https://x.test/?token=1")),
        );
        log.session_expired(9);
        log.exiting("idle");
        let text = std::fs::read_to_string(&path).expect("read");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 6, "{text}");
        assert!(lines[2].ends_with("shell_lost generation=2 reason=queue_full error=none"));
        assert!(lines[3].ends_with("shell_lost generation=3 reason=reader_ended error=malformed"));
        assert!(
            !text.contains("token") && !text.contains("x.test"),
            "{text}"
        );
        let mode = std::fs::metadata(&path).expect("meta").permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn a_missing_folder_is_never_created() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("logs").join("panel-service.log");
        assert!(ServiceLog::open(&path).is_err());
        assert!(!dir.path().join("logs").exists());
        ServiceLog::disabled().exiting("idle");
    }
}
