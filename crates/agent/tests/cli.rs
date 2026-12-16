//! End-to-end CLI tests for the `orbit-agent` binary (`--version`, `--help`, unknown args).

use std::process::Command;
use std::time::{Duration, Instant};

const AGENT_BIN: &str = env!("CARGO_BIN_EXE_orbit-agent");
const EXPECTED_VERSION: &str = env!("CARGO_PKG_VERSION");

#[test]
fn version_flags_print_version_and_exit_quickly_without_creating_socket() {
    for flag in ["--version", "-V"] {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("state");
        let socket_path = dir.path().join("orbit-agent.sock");

        let started = Instant::now();
        let output = Command::new(AGENT_BIN)
            .arg(flag)
            .env("ORBIT_STATE_DIR", &state_dir)
            .env("ORBIT_IPC_SOCKET", &socket_path)
            .env("ORBIT_NODE", "should-not-start")
            .env("ORBIT_NATS_CREDENTIALS", dir.path().join("missing.nkey"))
            .output()
            .unwrap();
        let elapsed = started.elapsed();

        assert!(
            output.status.success(),
            "{flag} exited with {:?}: stderr={}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            elapsed < Duration::from_secs(5),
            "{flag} took too long: {elapsed:?}"
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            format!("orbit-agent {EXPECTED_VERSION}\n"),
            "stdout for {flag}"
        );
        assert!(
            output.stderr.is_empty(),
            "unexpected stderr for {flag}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            !socket_path.exists(),
            "{flag} must not create IPC socket {}",
            socket_path.display()
        );
        assert!(
            !state_dir.exists(),
            "{flag} must not create state dir {}",
            state_dir.display()
        );
    }
}

#[test]
fn help_flags_print_usage_and_exit_zero_without_creating_socket() {
    for flag in ["--help", "-h"] {
        let dir = tempfile::tempdir().unwrap();
        let socket_path = dir.path().join("orbit-agent.sock");

        let output = Command::new(AGENT_BIN)
            .arg(flag)
            .env("ORBIT_IPC_SOCKET", &socket_path)
            .output()
            .unwrap();

        assert!(
            output.status.success(),
            "{flag} exited with {:?}: stderr={}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains("Usage:"),
            "missing usage for {flag}: {stdout}"
        );
        assert!(
            stdout.contains("--version"),
            "missing --version in {stdout}"
        );
        assert!(stdout.contains("--help"), "missing --help in {stdout}");
        assert!(output.stderr.is_empty());
        assert!(!socket_path.exists());
    }
}

#[test]
fn unknown_argument_exits_two_without_creating_socket() {
    let dir = tempfile::tempdir().unwrap();
    let socket_path = dir.path().join("orbit-agent.sock");

    let output = Command::new(AGENT_BIN)
        .arg("--definitely-unknown-flag")
        .env("ORBIT_IPC_SOCKET", &socket_path)
        .output()
        .unwrap();

    assert_eq!(
        output.status.code(),
        Some(2),
        "unknown arg should exit 2, got {:?}",
        output.status
    );
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("--definitely-unknown-flag") && stderr.contains("--help"),
        "unexpected stderr: {stderr}"
    );
    assert!(!socket_path.exists());
}
