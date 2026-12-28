//! The host's command line refuses a wrong identity, `--install-if-missing` without CEF, and a
//! missing runtime without the flag, each before it prints `READY` (macOS only).

#![cfg(target_os = "macos")]
#![expect(clippy::expect_used, reason = "test assertions")]

use std::process::{Command, Output, Stdio};

const PINNED: &str = conn_web::PINNED_CEF_ARCHIVE_SHA256;
const OTHER: &str = "abababababababababababababababababababababababababababababababab";

fn host(args: &[&str], cef_dir: &std::path::Path) -> Output {
    let root = tempfile::tempdir().expect("tempdir");
    Command::new(env!("CARGO_BIN_EXE_conn-cef-host"))
        .args(args)
        .arg("--socket-dir")
        .arg(root.path().join("ns"))
        .env("CONN_GPUI_CEF_DIR", cef_dir)
        .stdin(Stdio::null())
        .output()
        .expect("run conn-cef-host")
}

fn refused(output: &Output, why: &str) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{why}: {stderr}");
    assert!(!stdout.contains("READY"), "{why}: no READY ({stdout})");
    assert!(
        !stdout.contains("DOWNLOADING"),
        "{why}: no download ({stdout})"
    );
}

#[test]
fn a_wrong_identity_is_refused_before_ready() {
    let empty = tempfile::tempdir().expect("tempdir");
    let profile = tempfile::tempdir().expect("tempdir");
    let profile = profile.path().to_str().expect("utf8");
    for (backend, archive, channel) in [
        ("cef", OTHER, "dev"),
        ("cef", PINNED, "release"),
        ("stub", OTHER, "dev"),
        ("stub", PINNED, "release"),
    ] {
        let mut args = vec![
            "--backend",
            backend,
            "--cef-archive-sha256",
            archive,
            "--channel",
            channel,
        ];
        if backend == "cef" {
            args.extend(["--profile-dir", profile]);
        }
        let output = host(&args, empty.path());
        refused(&output, &format!("{backend} {archive} {channel}"));
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("--"),
            "names the flag"
        );
    }
}

#[test]
fn install_if_missing_needs_the_cef_backend() {
    let empty = tempfile::tempdir().expect("tempdir");
    let output = host(
        &[
            "--backend",
            "stub",
            "--cef-archive-sha256",
            PINNED,
            "--channel",
            "dev",
            "--install-if-missing",
        ],
        empty.path(),
    );
    refused(&output, "stub with --install-if-missing");
    assert!(String::from_utf8_lossy(&output.stderr).contains("--install-if-missing"));
}

#[test]
fn a_missing_runtime_fails_closed_without_the_flag() {
    // An empty CEF root: nothing is installed there, and nothing is downloaded.
    let empty = tempfile::tempdir().expect("tempdir");
    let profile = tempfile::tempdir().expect("tempdir");
    let log = profile.path().join("cef-host.log");
    let output = host(
        &[
            "--backend",
            "cef",
            "--cef-archive-sha256",
            PINNED,
            "--channel",
            "dev",
            "--profile-dir",
            profile.path().to_str().expect("utf8"),
            "--log-file",
            log.to_str().expect("utf8"),
        ],
        empty.path(),
    );
    refused(&output, "missing runtime");
    let log = std::fs::read_to_string(log).expect("log");
    let lines: Vec<&str> = log.lines().collect();
    assert_eq!(lines.len(), 2, "{log}");
    assert!(lines[0].contains("Z starting pid="), "{log}");
    assert!(
        lines[1].contains("Z startup_failed reason=the pinned CEF runtime is not usable: "),
        "{log}"
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("--install-if-missing"),
        "says how to install"
    );
    assert_eq!(
        std::fs::read_dir(empty.path()).expect("read").count(),
        0,
        "nothing was written to the CEF root"
    );
}
