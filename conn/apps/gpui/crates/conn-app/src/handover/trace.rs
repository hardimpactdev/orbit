//! The handover's record on disk (`open -g` discards the new copy's stderr): one line per phase,
//! `<UTC time> pid=<pid> <event>`, in `logs/handover.log` beside the app's other files
//! (`CONN_GPUI_CONFIG_DIR`, else `~/Library/Application Support/conn-gpui`), `0600`. Past
//! [`MAX_BYTES`] it moves to `handover.log.1`. A failed write is dropped.

use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_BYTES: u64 = 64 * 1024;

/// Appends `event` as one line. Unit tests write nothing unless `CONN_GPUI_CONFIG_DIR` is set.
pub(crate) fn note(event: impl std::fmt::Display) {
    static PATH: OnceLock<Option<PathBuf>> = OnceLock::new();
    let Some(path) = PATH.get_or_init(log_path) else {
        return;
    };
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
