//! The handover's record on disk (`open -g` discards the new copy's stderr): one line per phase,
//! `<UTC time> pid=<pid> <event>`, in `logs/handover.log` beside the app's other files
//! (`CONN_GPUI_CONFIG_DIR`, else `~/Library/Application Support/conn-gpui`), `0600`. Past
//! [`MAX_BYTES`] it moves to `handover.log.1`. A failed write is dropped.
//!
//! The CEF host keeps its own lifecycle log beside it, `logs/cef-host.log`, which
//! [`install_cef_host_diagnostics`] names for the hosts Commander launches; every host session
//! that ends is noted here as `cef_host_ended clean=… views=… phase=… reason=…`, with the
//! reason reduced to a short token that carries no path or URL.
//!
//! The panel service keeps its own lifecycle log the same way, `logs/panel-service.log`, which
//! [`install_panel_service_diagnostics`] names for the services Commander starts; every service
//! connection Commander loses is noted here as `panel_service_lost pid=… reason=… error=…`, both
//! values drawn from closed sets of fixed labels (never error text).

use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_BYTES: u64 = 64 * 1024;
/// The CEF host's own lifecycle log, beside `handover.log`.
const CEF_HOST_LOG: &str = "cef-host.log";
/// The panel service's own lifecycle log, beside `handover.log`.
const PANEL_SERVICE_LOG: &str = "panel-service.log";
/// The longest `reason` a `cef_host_ended` line carries.
const MAX_REASON_CHARS: usize = 96;

/// Appends `event` as one line. Unit tests write nothing unless `CONN_GPUI_CONFIG_DIR` is set.
pub(crate) fn note(event: impl std::fmt::Display) {
    static PATH: OnceLock<Option<PathBuf>> = OnceLock::new();
    let Some(path) = PATH.get_or_init(log_path) else {
        return;
    };
    note_at(path, event);
}

/// [`note`] to the log at `path`.
fn note_at(path: &Path, event: impl std::fmt::Display) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let line = format!(
        "{} pid={} {event}\n",
        utc_millis(now.as_secs(), now.subsec_millis()),
        std::process::id()
    );
    let _ = append(path, &line);
}

fn log_path() -> Option<PathBuf> {
    let dir = match std::env::var_os("CONN_GPUI_CONFIG_DIR").filter(|dir| !dir.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None if cfg!(test) => return None,
        None => {
            PathBuf::from(std::env::var_os("HOME")?).join("Library/Application Support/conn-gpui")
        }
    };
    Some(dir.join("logs").join("handover.log"))
}

/// Names `cef-host.log` beside the handover log as the lifecycle log of every CEF host this
/// process launches, and notes every host session that ends in the handover log. Unit tests
/// change nothing unless `CONN_GPUI_CONFIG_DIR` is set.
pub(crate) fn install_cef_host_diagnostics() {
    if let Some(dir) = log_path().as_deref().and_then(Path::parent) {
        configure_cef_host_diagnostics(conn_web::host_runtime::HostRuntime::global(), dir);
    }
}

/// [`install_cef_host_diagnostics`] for `runtime`, with its logs in `logs_dir`.
fn configure_cef_host_diagnostics(runtime: &conn_web::host_runtime::HostRuntime, logs_dir: &Path) {
    // The host opens its log but never creates its folder.
    let made = std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(logs_dir);
    if made.is_ok() {
        runtime.set_host_log_file(Some(logs_dir.join(CEF_HOST_LOG)));
    }
    let handover = logs_dir.join("handover.log");
    runtime.set_session_ended_hook(Some(Arc::new(
        move |ended: &conn_web::host_runtime::SessionEnded| {
            note_at(&handover, cef_host_ended(ended));
        },
    )));
}

/// Names `panel-service.log` beside the handover log as the lifecycle log of every panel service
/// this process starts, and notes every lost service connection in the handover log. Unit tests
/// change nothing unless `CONN_GPUI_CONFIG_DIR` is set. Nothing connects here: the service still
/// starts only for a bridge panel, and never where [`conn_panel_browser::panel_service::disabled`]
/// says so.
pub(crate) fn install_panel_service_diagnostics() {
    if let Some(dir) = log_path().as_deref().and_then(Path::parent) {
        configure_panel_service_diagnostics(conn_panel_browser::panel_service::runtime(), dir);
    }
}

/// [`install_panel_service_diagnostics`] for `runtime`, with its logs in `logs_dir`.
fn configure_panel_service_diagnostics(
    runtime: &conn_panel_browser::panel_service::PanelServiceRuntime,
    logs_dir: &Path,
) {
    // The service opens its log but never creates its folder.
    let made = std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(logs_dir);
    if made.is_ok() {
        runtime.set_service_log_file(Some(logs_dir.join(PANEL_SERVICE_LOG)));
    }
    let handover = logs_dir.join("handover.log");
    runtime.set_lost_hook(Some(Arc::new(
        move |report: &conn_panel_browser::panel_service::LostReport| {
            note_at(&handover, panel_service_lost(report));
        },
    )));
}

/// `panel_service_lost pid=<pid> reason=<side> error=<kind>`: fixed labels only.
fn panel_service_lost(report: &conn_panel_browser::panel_service::LostReport) -> String {
    format!(
        "panel_service_lost pid={} reason={} error={}",
        report.pid,
        report.side.label(),
        report.kind.label()
    )
}

/// `cef_host_ended clean=<bool> views=<n> phase=<phase> reason=<token>`.
fn cef_host_ended(ended: &conn_web::host_runtime::SessionEnded) -> String {
    format!(
        "cef_host_ended generation={} clean={} views={} phase={} reason={}",
        ended.generation,
        ended.clean,
        ended.view_count,
        ended.phase,
        reason_token(&ended.why)
    )
}

/// `why` as one short token: cut before the first path or URL (`/`), every character but ASCII
/// letters, digits and `_-.:()` turned into `_`, at most [`MAX_REASON_CHARS`].
fn reason_token(why: &str) -> String {
    let head = why.split('/').next().unwrap_or_default().trim();
    let token: String = head
        .chars()
        .take(MAX_REASON_CHARS)
        .map(|c| {
            if c.is_ascii_alphanumeric() || "_-.:()".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect();
    if token.is_empty() {
        "unknown".into()
    } else {
        token
    }
}

/// `2026-12-19T10:36:49.041Z`.
fn utc_millis(unix_secs: u64, millis: u32) -> String {
    let (year, month, day) = crate::panic_log::civil_from_days(unix_secs / 86_400);
    let second = unix_secs % 86_400;
    let (hour, minute, second) = (second / 3_600, second % 3_600 / 60, second % 60);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

/// Appends `line` in one write to a regular file of this user's, never through a symlink,
/// creating its folder (`0700`) first.
fn append(path: &Path, line: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
    }
    let open = || {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
    };
    let mut file = open()?;
    let meta = file.metadata()?;
    if !meta.is_file() || Some(meta.uid()) != super::current_uid() {
        return Err(std::io::Error::other(
            "the handover log is not this user's file",
        ));
    }
    if meta.len() >= MAX_BYTES {
        let mut rotated = path.as_os_str().to_owned();
        rotated.push(".1");
        std::fs::rename(path, rotated)?;
        file = open()?;
    }
    file.write_all(line.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ended(
        clean: bool,
        why: &str,
        views: usize,
        phase: &'static str,
    ) -> conn_web::host_runtime::SessionEnded {
        conn_web::host_runtime::SessionEnded {
            generation: 3,
            clean,
            why: why.into(),
            view_count: views,
            phase,
        }
    }

    #[test]
    fn handover_wires_the_cef_host_log_beside_the_handover_log() {
        let temp = tempfile::tempdir().expect("tempdir");
        let logs = temp.path().join("logs");
        let runtime = conn_web::host_runtime::HostRuntime::new();
        configure_cef_host_diagnostics(&runtime, &logs);
        assert_eq!(runtime.host_log_file(), Some(logs.join("cef-host.log")));
        #[cfg(target_os = "macos")]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&logs).expect("logs").permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "the folder the host's log goes in");
        }
    }

    #[test]
    fn handover_notes_sanitized_cef_host_ended_lines() {
        let temp = tempfile::tempdir().expect("tempdir");
        let logs = temp.path().join("logs");
        let path = logs.join("handover.log");
        note_at(
            &path,
            cef_host_ended(&ended(true, "host shut down: HostExiting", 0, "idle")),
        );
        note_at(
            &path,
            cef_host_ended(&ended(
                false,
                "insecure socket location: /Users/nick/secret https://x.test/?token=1",
                2,
                "failed",
            )),
        );
        let text = std::fs::read_to_string(&path).expect("read");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2, "{text}");
        assert!(
            lines[0].ends_with(
                "cef_host_ended generation=3 clean=true views=0 phase=idle \
                 reason=host_shut_down:_HostExiting"
            ),
            "{text}"
        );
        assert!(
            lines[1].ends_with(
                "cef_host_ended generation=3 clean=false views=2 phase=failed \
                 reason=insecure_socket_location:"
            ),
            "{text}"
        );
        for secret in ["nick", "secret", "token", "x.test"] {
            assert!(!text.contains(secret), "{secret} leaked: {text}");
        }
        assert_eq!(reason_token(&"z".repeat(500)).len(), MAX_REASON_CHARS);
        assert_eq!(reason_token("/only/a/path"), "unknown");
    }

    #[test]
    fn handover_hook_records_a_session_end_in_the_handover_log() {
        let temp = tempfile::tempdir().expect("tempdir");
        let logs = temp.path().join("logs");
        let runtime: &'static conn_web::host_runtime::HostRuntime =
            Box::leak(Box::new(conn_web::host_runtime::HostRuntime::new()));
        configure_cef_host_diagnostics(runtime, &logs);
        // Nothing runs: a lost host of no session changes nothing and notes nothing.
        runtime.host_lost(1, "gone");
        assert!(!logs.join("handover.log").exists());
    }

    #[test]
    fn handover_wires_the_panel_service_log_beside_the_handover_log() {
        let temp = tempfile::tempdir().expect("tempdir");
        let logs = temp.path().join("logs");
        let runtime = conn_panel_browser::panel_service::PanelServiceRuntime::new();
        configure_panel_service_diagnostics(&runtime, &logs);
        assert_eq!(
            runtime.service_log_file(),
            Some(logs.join("panel-service.log"))
        );
        #[cfg(target_os = "macos")]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&logs).expect("logs").permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "the folder the service's log goes in");
        }
        // Wiring starts nothing.
        assert!(!runtime.started());
    }

    #[test]
    fn handover_notes_allowlisted_panel_service_lost_lines() {
        use conn_panel_browser::panel_service::{LinkErrorKind, LostReport, LostSide};
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("logs").join("handover.log");
        let sides = [LostSide::ReaderEnded, LostSide::WriterFailed];
        let kinds = [
            LinkErrorKind::Disconnected,
            LinkErrorKind::TimedOut,
            LinkErrorKind::Cancelled,
            LinkErrorKind::Codec,
            LinkErrorKind::Malformed,
            LinkErrorKind::Io,
            LinkErrorKind::Other,
        ];
        for side in sides {
            for kind in kinds {
                note_at(
                    &path,
                    panel_service_lost(&LostReport {
                        pid: 42,
                        side,
                        kind,
                    }),
                );
            }
        }
        let text = std::fs::read_to_string(&path).expect("read");
        const REASONS: [&str; 2] = ["reader_ended", "writer_failed"];
        const ERRORS: [&str; 7] = [
            "disconnected",
            "timed_out",
            "cancelled",
            "codec",
            "malformed",
            "io",
            "other",
        ];
        let mut lines = 0;
        for line in text.lines() {
            lines += 1;
            let (_, event) = line.split_once(" pid=").expect("pid");
            let rest = event
                .split_once(" panel_service_lost pid=42 reason=")
                .expect("panel_service_lost")
                .1;
            let (reason, error) = rest.split_once(" error=").expect("error");
            assert!(REASONS.contains(&reason), "{line}");
            assert!(ERRORS.contains(&error), "{line}");
        }
        assert_eq!(lines, sides.len() * kinds.len());
    }

    #[test]
    fn timestamps_carry_milliseconds() {
        assert_eq!(utc_millis(1_797_676_609, 41), "2026-12-19T10:36:49.041Z");
        assert_eq!(utc_millis(0, 999), "1970-01-01T00:00:00.999Z");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_log_rotates_stays_private_and_refuses_symlinks() {
        use std::os::unix::fs::PermissionsExt as _;
        let temp = tempfile::tempdir().expect("tempdir");
        // A fresh install: `logs/` does not exist yet.
        let path = temp.path().join("logs").join("handover.log");
        append(&path, "first\n").expect("first line");
        assert_eq!(std::fs::read_to_string(&path).expect("read"), "first\n");
        let line = format!("{}\n", "x".repeat(1023));
        for _ in 0..70 {
            append(&path, &line).expect("append");
        }
        let len = |path: &Path| std::fs::metadata(path).expect("meta").len();
        assert!(len(&path) < MAX_BYTES && len(&path.with_extension("log.1")) >= MAX_BYTES);
        let mode = |path: &Path| std::fs::metadata(path).expect("meta").permissions().mode();
        assert_eq!(mode(&path) & 0o777, 0o600);
        assert_eq!(mode(&temp.path().join("logs")) & 0o777, 0o700);

        let link = temp.path().join("logs").join("link.log");
        std::os::unix::fs::symlink(&path, &link).expect("symlink");
        assert!(
            append(&link, "no\n").is_err(),
            "a symlink is never followed"
        );
    }
}
