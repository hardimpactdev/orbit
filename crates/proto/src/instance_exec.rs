//! The node order that runs one bounded command inside a restricted task Instance's container, for `instance:exec`.

use std::{fmt, time::Duration};

use serde::{Deserialize, Serialize};

use crate::{INSTANCE_WORKSPACE, is_canonical_path};

/// The most bytes a command may hold.
pub const COMMAND_BYTES: usize = 16 * 1024;
/// The most bytes each redacted output tail holds.
pub const OUTPUT_BYTES: usize = 32 * 1024;
/// How long a command may run when the request names no limit.
pub const DEFAULT_TIMEOUT_SECONDS: u32 = 600;
/// The longest a command may run.
pub const MAX_TIMEOUT_SECONDS: u32 = 3600;
/// How long a command that ran out of time may take to end after `SIGTERM`, before `SIGKILL`.
pub const KILL_AFTER_SECONDS: u32 = 10;
/// What an order may take beside its command: the wait for the Instance, the checks and the launch, the kill, and the
/// wait until everything the command started is gone.
pub const MARGIN: Duration = Duration::from_secs(240);

/// The codes an `instance.exec` fails with.
pub mod error_code {
    /// The command could not be started, or its outcome is unknown. The message says which.
    pub const FAILED: &str = "instance.exec_failed";
    /// The command ran out of time and was killed. The failure's details hold its [`Executed`](super::Executed).
    pub const TIMEOUT: &str = "instance.exec_timeout";
    /// The agent stopped while the command ran. The command is never run again under the same order.
    pub const INTERRUPTED: &str = "instance.exec_interrupted";
    /// The Instance is not a restricted Linux task Instance.
    pub const RESTRICTED_REQUIRED: &str = "instance.restricted_required";
}

fn default_timeout() -> u32 {
    DEFAULT_TIMEOUT_SECONDS
}

/// The command to run. [`Exec::check`] holds its bounds.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Exec {
    pub instance_id: i64,
    /// A Bash script, run with `-e` as `agent`. It may hold secrets, so it never reaches a record, log or error.
    pub command: String,
    /// The folder to run in, relative to the workspace; the workspace itself when absent or `.`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default = "default_timeout")]
    pub timeout_seconds: u32,
}

/// Leaves the command's text out.
impl fmt::Debug for Exec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Exec")
            .field("instance_id", &self.instance_id)
            .field("command_bytes", &self.command.len())
            .field("cwd", &self.cwd)
            .field("timeout_seconds", &self.timeout_seconds)
            .finish()
    }
}

/// A field outside its bounds, and the rule it breaks. It never holds the field's value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Invalid {
    pub field: &'static str,
    pub rule: &'static str,
}

impl Exec {
    /// Checks every bound of the request.
    ///
    /// # Errors
    ///
    /// The first field outside its bounds.
    pub fn check(&self) -> Result<(), Invalid> {
        let invalid = |field, rule| Err(Invalid { field, rule });
        if self.instance_id < 1 {
            return invalid("instance_id", "must be a positive integer");
        }
        if self.command.trim().is_empty() {
            return invalid("command", "must not be empty");
        }
        if self.command.len() > COMMAND_BYTES {
            return invalid("command", "must hold at most 16384 bytes");
        }
        if self.command.contains('\0') {
            return invalid("command", "must not hold a NUL character");
        }
        if self.folder().is_none() {
            return invalid(
                "cwd",
                "must be a relative path inside the workspace, without '..', '//' or a trailing '/'",
            );
        }
        if !(1..=MAX_TIMEOUT_SECONDS).contains(&self.timeout_seconds) {
            return invalid("timeout_seconds", "must be from 1 to 3600");
        }
        Ok(())
    }

    /// The absolute folder [`Exec::cwd`] names in the container; `None` when it could leave the workspace.
    #[must_use]
    pub fn folder(&self) -> Option<String> {
        match self.cwd.as_deref() {
            None | Some(".") => Some(INSTANCE_WORKSPACE.to_owned()),
            Some(cwd) => {
                Some(format!("{INSTANCE_WORKSPACE}/{cwd}")).filter(|path| is_canonical_path(path))
            }
        }
    }

    /// How long the node may take to answer an order whose command may run `timeout_seconds`.
    #[must_use]
    pub fn budget(timeout_seconds: u32) -> Duration {
        Duration::from_secs(timeout_seconds.min(MAX_TIMEOUT_SECONDS).into()) + MARGIN
    }
}

/// What the agent knows about the command of a failed `instance.exec`, as the step that failed.
pub mod failed_step {
    /// The command was never started.
    pub const NOTHING_RAN: &str = "nothing_ran";
    /// It may have run, and nothing of it is left.
    pub const STOPPED: &str = "command_stopped";
    /// Nobody could confirm that everything it started has stopped.
    pub const STOP_UNCONFIRMED: &str = "stop_unconfirmed";
}

/// What an `instance.exec` that failed with `code` at `step` means for its caller, in fixed words: the agent's own could quote the
/// command. `timed_out` says how the command itself ended, when that is known. None for any other code.
#[must_use]
pub fn failure_text(
    code: &str,
    step: Option<&str>,
    timed_out: Option<bool>,
) -> Option<&'static str> {
    Some(match (code, step, timed_out) {
        (error_code::TIMEOUT, ..) => "The command ran out of time and was killed.",
        (error_code::FAILED, Some(failed_step::STOP_UNCONFIRMED), Some(true)) => {
            "The command ran out of time, but it could not be confirmed stopped; processes it started may still run."
        }
        (error_code::FAILED, Some(failed_step::STOP_UNCONFIRMED), Some(false)) => {
            "The command ended, but processes it started could not be confirmed stopped and may still run."
        }
        (error_code::FAILED, Some(failed_step::STOP_UNCONFIRMED), None) => {
            "Contact with the command was lost; it may have run, and processes it started may still run."
        }
        (error_code::FAILED, Some(failed_step::NOTHING_RAN), _) => {
            "Could not start the command in the Instance; nothing ran."
        }
        (error_code::FAILED, Some(failed_step::STOPPED), _) => {
            "Contact with the command was lost; it may have run and was stopped."
        }
        (error_code::FAILED, ..) => {
            "The command's outcome is unknown; it may have run, and processes it started may still run."
        }
        (error_code::INTERRUPTED, ..) => "The Orbit Agent stopped while the command ran.",
        _ => return None,
    })
}

/// How the command ended, with the redacted tail of each output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Executed {
    /// The command's exit status; `None` when it ran out of time.
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub stdout: String,
    pub stderr: String,
    /// Whether either output held more than its tail.
    pub truncated: bool,
    pub duration_ms: u64,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn exec(fields: &serde_json::Value) -> Exec {
        let mut order = json!({"instance_id": 7, "command": "true"});
        for (key, value) in fields.as_object().unwrap() {
            order[key] = value.clone();
        }
        serde_json::from_value(order).unwrap()
    }

    #[test]
    fn instance_exec_round_trips_defaults_and_refuses_unknown_fields() {
        let order = exec(&json!({}));
        assert_eq!((order.cwd.as_deref(), order.timeout_seconds), (None, 600));
        assert_eq!(order.folder().as_deref(), Some("/srv/workspace"));
        let named = exec(&json!({"cwd": "apps/web", "timeout_seconds": 5}));
        assert_eq!(named.folder().as_deref(), Some("/srv/workspace/apps/web"));
        for order in [order, named] {
            let wire = serde_json::to_value(&order).unwrap();
            assert_eq!(serde_json::from_value::<Exec>(wire).unwrap(), order);
        }
        let mut unknown = json!({"instance_id": 7, "command": "true", "user": "root"});
        assert!(serde_json::from_value::<Exec>(unknown.clone()).is_err());
        unknown.as_object_mut().unwrap().remove("user");
        assert!(serde_json::from_value::<Exec>(unknown).is_ok());

        let done = json!({"exit_code": 7, "timed_out": false, "stdout": "a", "stderr": "b",
            "truncated": false, "duration_ms": 12});
        let executed: Executed = serde_json::from_value(done.clone()).unwrap();
        assert_eq!(serde_json::to_value(&executed).unwrap(), done);
        let mut unknown = done;
        unknown["output"] = json!("x");
        assert!(serde_json::from_value::<Executed>(unknown).is_err());
    }

    #[test]
    fn instance_exec_bounds_name_the_field_and_never_its_value() {
        let longest = "x".repeat(COMMAND_BYTES);
        for ok in [
            json!({"command": longest}),
            json!({"cwd": "."}),
            json!({"cwd": "a..b/c"}),
            json!({"timeout_seconds": 1}),
            json!({"timeout_seconds": 3600}),
        ] {
            assert_eq!(exec(&ok).check(), Ok(()));
        }
        for (fields, field) in [
            (json!({"instance_id": 0}), "instance_id"),
            (json!({"command": ""}), "command"),
            (json!({"command": " \n\t"}), "command"),
            (json!({"command": format!("{longest}x")}), "command"),
            // The limit counts bytes, not characters.
            (
                json!({"command": "é".repeat(COMMAND_BYTES / 2 + 1)}),
                "command",
            ),
            (json!({"command": "a\0b"}), "command"),
            (json!({"cwd": ""}), "cwd"),
            (json!({"cwd": "/etc"}), "cwd"),
            (json!({"cwd": "/srv/workspace"}), "cwd"),
            (json!({"cwd": ".."}), "cwd"),
            (json!({"cwd": "a/../../etc"}), "cwd"),
            (json!({"cwd": "a\nb"}), "cwd"),
            (json!({"timeout_seconds": 0}), "timeout_seconds"),
            (json!({"timeout_seconds": 3601}), "timeout_seconds"),
        ] {
            assert_eq!(exec(&fields).check().unwrap_err().field, field, "{field}");
        }
        assert_eq!(Exec::budget(u32::MAX), Exec::budget(3600));
    }

    #[test]
    fn instance_exec_debug_leaves_the_command_out() {
        let order = exec(&json!({"command": "deploy --token synthetic-value"}));
        let text = format!("{order:?}");
        assert!(text.contains("command_bytes: 30"), "{text}");
        assert!(!text.contains("synthetic-value"), "{text}");
    }
}
