//! The server reads the login shell's `PATH` before it detects Codex.
//!
//! The binary starts with a stand-in login shell (`$SHELL`) whose `PATH` holds a stub `codex`,
//! and an inherited `PATH` without one. Codex must be among the providers the server names at
//! start. No real `codex` runs: the stub is the only one on either `PATH`, and the inherited
//! `PATH` is `/usr/bin:/bin`.
#![cfg(unix)]

use std::{
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::mpsc,
    time::Duration,
};

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn codex_found_only_on_the_login_shell_path_is_a_provider() {
    let dir = TempDir(std::env::temp_dir().join(format!(
        "conn-login-path-{}-{}",
        std::process::id(),
        conn_support::time::now_ms()
    )));
    let bin = dir.0.join("login-bin");
    std::fs::create_dir_all(&bin).unwrap();
    // A stub that answers any call and does nothing.
    conn_support::test_util::executable(
        &bin.join("codex"),
        "#!/bin/sh\necho 'codex-cli 0.0.0'\nexit 0\n",
    )
    .unwrap();
    // `<shell> -ilc <capture>`: the profile sets PATH, then the capture runs.
    let shell = dir.0.join("login-shell");
    conn_support::test_util::executable(
        &shell,
        &format!(
            "#!/bin/sh\nPATH='{}:/usr/bin:/bin'; export PATH\nexec /bin/sh -c \"$2\"\n",
            bin.display()
        ),
    )
    .unwrap();
    let state = dir.0.join("state");
    std::fs::create_dir(&state).unwrap();
    std::fs::write(
        state.join("settings.json"),
        r#"{"providerInstances":{"customGrok":{"driver":"grok","config":{}}}}"#,
    )
    .unwrap();
    let names = start_server(&state, &dir.0, &shell);
    assert!(names.split(", ").any(|n| n == "customGrok"), "{names}");
    assert!(
        names.split(", ").any(|n| n == "codex"),
        "codex is not a provider: {names}"
    );
}

#[test]
fn serve_ignores_stale_state_across_restarts() {
    let dir = TempDir(std::env::temp_dir().join(conn_support::uuid_v4()));
    let state = dir.0.join("state");
    std::fs::create_dir_all(&state).unwrap();
    let stale = state.join("statev2.sqlite");
    let bytes = b"stale data that SQLite cannot open";
    std::fs::write(&stale, bytes).unwrap();
    let modified = stale.metadata().unwrap().modified().unwrap();
    std::fs::write(
        state.join("settings.json"),
        r#"{"providers":{"grok":{"enabled":false}}}"#,
    )
    .unwrap();
    let mut first_id = None;
    for _ in 0..2 {
        start_server(&state, &dir.0, Path::new("/bin/sh"));
        assert!(state.join("engine.sqlite").is_file());
        assert!(state.join("app.sqlite").is_file());
        let id = std::fs::read(state.join("environment-id")).unwrap();
        assert_eq!(first_id.get_or_insert_with(|| id.clone()), &id);
        assert_eq!(std::fs::read(&stale).unwrap(), bytes);
        assert_eq!(stale.metadata().unwrap().modified().unwrap(), modified);
        for suffix in ["-wal", "-shm", "-journal"] {
            assert!(!state.join(format!("statev2.sqlite{suffix}")).exists());
        }
        let settings: serde_json::Value =
            serde_json::from_slice(&std::fs::read(state.join("settings.json")).unwrap()).unwrap();
        assert!(settings.get("providers").is_none());
    }
}

fn start_server(state: &Path, home: &Path, shell: &Path) -> String {
    let mut child = Command::new(env!("CARGO_BIN_EXE_conn-server"))
        .args([
            "serve",
            "--listen",
            "127.0.0.1:0",
            "--no-browser",
            "--state-dir",
        ])
        .arg(state)
        .arg(home)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("SHELL", shell)
        .env("HOME", home)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("start the test server");
    let stdout = child
        .stdout
        .take()
        .expect("capture server readiness output");
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Some(names) = line.strip_prefix("providers: ") {
                let _ = tx.send(names.to_owned());
                return;
            }
        }
    });
    let names = rx.recv_timeout(Duration::from_secs(60));
    // Stop the server by its own handle before any assertion.
    let _ = child.kill();
    let _ = child.wait();
    names.expect("the server named its providers")
}
