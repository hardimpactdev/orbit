//! Process tests for the `orbit-hub` command line: what it refuses, it refuses before it boots.

use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt as _;
use std::path::Path;
use std::process::{Command, Output};

use base64::Engine as _;

/// Runs `orbit-hub` in `dir` with a configuration that boots as far as the migrations, on a database that does not
/// exist yet. Nothing listens at its NATS URL.
fn orbit_hub(dir: &Path, args: &[OsString]) -> Output {
    // Synthetic: the Hub takes both of its keys as `base64:` and 32 bytes.
    let key = format!(
        "base64:{}",
        base64::engine::general_purpose::STANDARD.encode([7; 32])
    );
    Command::new(env!("CARGO_BIN_EXE_orbit-hub"))
        .args(args)
        .current_dir(dir)
        .env_clear()
        .env("APP_KEY", &key)
        .env("ORBIT_DB", dir.join("orbit.db"))
        .env("ORBIT_LISTEN", "127.0.0.1:0")
        .env("ORBIT_NATS_SEED", &key)
        .env("ORBIT_NATS_URL", "nats://127.0.0.1:1")
        .env("ORBIT_WIREGUARD_CIDR", "10.44.0.0/24")
        .output()
        .unwrap()
}

#[test]
fn a_refused_command_line_never_touches_the_database() {
    for (args, message) in [
        (
            vec!["removed-helper".into()],
            "orbit-hub: unknown command \"removed-helper\"\n",
        ),
        (
            vec![OsString::from_vec(b"nats-config\xff".to_vec())],
            "orbit-hub: unknown command \"nats-config\u{fffd}\"\n",
        ),
        (
            vec!["serve".into(), "--bogus".into()],
            "orbit-hub: serve takes no arguments\n",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let output = orbit_hub(dir.path(), &args);
        assert_eq!(output.status.code(), Some(2), "{args:?}: {output:?}");
        assert_eq!(String::from_utf8_lossy(&output.stderr), message);
        assert!(output.stdout.is_empty(), "{args:?}: {output:?}");
        let left: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
        assert!(left.is_empty(), "{args:?} left {left:?}");
    }
}

/// The control for the test above: the same configuration does migrate when the command line asks to serve.
#[test]
fn bare_and_serve_boot_and_migrate() {
    for args in [vec![], vec!["serve".into()]] {
        let dir = tempfile::tempdir().unwrap();
        let output = orbit_hub(dir.path(), &args);
        // Without a broker the boot ends once the Hub has migrated.
        assert!(!output.status.success(), "{args:?}: {output:?}");
        assert!(dir.path().join("orbit.db").exists(), "{args:?}: {output:?}");
    }
}
