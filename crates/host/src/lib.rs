//! Host primitives that the agent's whole actions call. Each acts on one resource of this machine and makes it reach one
//! state. Every command is fixed here; no argument list comes from the caller.
//!
//! - [`package_ensure`]: one Debian package at one exact version, or absent; [`package_read`] reads it.
//!
//! Ported from the old Orbit executor's host crate (`apps/agent/crates/host` on `hardimpactdev/orbit` `main`). Its
//! signed orders, journal, relay and sealed output stay out: Omega's agent answers the Gateway over NATS.

mod package;

#[cfg(test)]
mod package_tests;

use std::io::Write as _;
use std::process::{Command, Stdio};
use std::time::Duration;

pub use package::{Installed, package_ensure, package_read};

const TIMEOUT: &str = "/usr/bin/timeout";
/// The only variable a change command's environment holds.
const CLEAN_PATH: &str = "/usr/sbin:/usr/bin:/sbin:/bin";

/// Why a primitive failed: a stable code, and a detail that names paths or packages, never secret content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub code: &'static str,
    pub detail: String,
}

impl Failure {
    pub fn new(code: &'static str, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: detail.into(),
        }
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.detail)
    }
}

impl std::error::Error for Failure {}

/// How a command run by [`System::exec`] ended.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Exit {
    /// The exit code, `None` when a signal ended it.
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl Exit {
    pub fn success(&self) -> bool {
        self.code == Some(0)
    }

    pub fn stdout(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    pub fn stderr(&self) -> String {
        String::from_utf8_lossy(&self.stderr).trim().to_owned()
    }
}

/// What the primitives need from the host: this machine in production, a double in the tests.
pub trait System {
    /// Runs a read with a time limit and an empty environment, so nothing the agent inherited reaches it, and returns its
    /// standard output.
    ///
    /// # Errors
    ///
    /// The command's standard error when it fails or cannot start.
    fn run_clean(&self, limit: Duration, argv: &[String]) -> Result<String, String>;

    /// Runs a command that changes the host, with a time limit and an environment that holds only a fixed `PATH`, and
    /// returns its standard output.
    ///
    /// # Errors
    ///
    /// The command's standard error when it fails or cannot start.
    fn change(&self, seconds: u32, argv: &[String]) -> Result<String, String>;

    /// Runs a command with a time limit, an environment that holds only a fixed `PATH`, and `stdin` on its standard input,
    /// and returns how it exited, whatever the code. Secrets go through `stdin`, never `argv`.
    ///
    /// # Errors
    ///
    /// A message when the command cannot start.
    fn exec(&self, seconds: u32, argv: &[String], stdin: Option<&[u8]>) -> Result<Exit, String>;
}

/// This machine: real commands, each bounded by `timeout`.
#[derive(Debug, Clone, Copy, Default)]
pub struct NodeSystem;

impl System for NodeSystem {
    fn run_clean(&self, limit: Duration, argv: &[String]) -> Result<String, String> {
        let millis = limit.as_millis();
        let limit = format!("{}.{:03}", millis / 1000, millis % 1000);
        let output = Command::new(TIMEOUT)
            .env_clear()
            .arg(limit)
            .args(argv)
            .stdin(Stdio::null())
            .output()
            .map_err(|error| error.to_string())?;
        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        } else {
            Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
        }
    }

    fn change(&self, seconds: u32, argv: &[String]) -> Result<String, String> {
        let output = Command::new(TIMEOUT)
            .arg(seconds.to_string())
            .args(argv)
            .env_clear()
            .env("PATH", CLEAN_PATH)
            .stdin(Stdio::null())
            .output()
            .map_err(|error| error.to_string())?;
        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        } else {
            Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
        }
    }

    fn exec(&self, seconds: u32, argv: &[String], stdin: Option<&[u8]>) -> Result<Exit, String> {
        let mut child = Command::new(TIMEOUT)
            .arg(seconds.to_string())
            .args(argv)
            .env_clear()
            .env("PATH", CLEAN_PATH)
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| error.to_string())?;
        if let (Some(mut input), Some(stdin)) = (child.stdin.take(), stdin) {
            // A command that exits before it reads its input is judged by its exit, not by the broken pipe.
            let _ = input.write_all(stdin);
        }
        let output = child
            .wait_with_output()
            .map_err(|error| error.to_string())?;
        Ok(Exit {
            code: output.status.code(),
            stdout: output.stdout,
            stderr: output.stderr,
        })
    }
}

/// The input in its typed shape, or `host.input_invalid`.
pub(crate) fn parse<T: serde::de::DeserializeOwned>(
    input: &serde_json::Value,
) -> Result<T, Failure> {
    serde_json::from_value(input.clone())
        .map_err(|error| Failure::new("host.input_invalid", error.to_string()))
}

pub(crate) fn invalid(detail: &str) -> Failure {
    Failure::new("host.input_invalid", detail.to_owned())
}

pub fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exec_passes_stdin_and_keeps_the_exit_code() {
        let exit = NodeSystem
            .exec(5, &strings(&["/usr/bin/cat"]), Some(b"secret-free input"))
            .expect("cat runs");
        assert!(exit.success());
        assert_eq!(exit.stdout(), "secret-free input");
        let exit = NodeSystem
            .exec(5, &strings(&["/usr/bin/false"]), None)
            .expect("false runs");
        assert_eq!(exit.code, Some(1));
    }

    #[test]
    fn exec_hands_the_command_only_a_fixed_path() {
        let exit = NodeSystem
            .exec(5, &strings(&["/usr/bin/env"]), None)
            .expect("env runs");
        assert_eq!(exit.stdout(), format!("PATH={CLEAN_PATH}\n"));
    }
}
