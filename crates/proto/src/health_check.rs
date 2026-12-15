//! Shared `health_check` contract for Process upgrades and Tool dependent checks.
//! Both the Gateway API and the node agent validate against this one rule.

use serde::{Deserialize, Serialize};

/// The most seconds a health check may take.
pub const MAX_HEALTH_SECONDS: u64 = 120;
/// The health check's timeout when `timeout_seconds` is left out.
pub const DEFAULT_HEALTH_SECONDS: u64 = 30;
/// The most arguments a health check command may carry.
pub const MAX_COMMAND_ARGS: usize = 64;
/// The most bytes one health check argument may carry.
pub const MAX_ARG_BYTES: usize = 4096;

/// A Process's own health check: a command that exits 0 when the Process serves.
/// It runs without a shell, on the node or in the container, and carries no secret.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthCheck {
    pub command: Vec<String>,
    /// How long it may keep failing before the check fails: 1 to 120 seconds, 30 when left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_seconds: Option<u64>,
}

/// Which field of [`HealthCheck`] failed validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HealthCheckError {
    Command,
    TimeoutSeconds,
}

impl std::fmt::Display for HealthCheckError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Command => f.write_str("health_check.command"),
            Self::TimeoutSeconds => f.write_str("health_check.timeout_seconds"),
        }
    }
}

impl std::error::Error for HealthCheckError {}

/// Whether `command` is a valid exec-form health check command: 1 to 64 non-empty single-line
/// arguments of at most 4096 bytes, with the executable as an absolute path or bare program name.
pub fn valid_command(command: &[String]) -> bool {
    !command.is_empty()
        && command.len() <= MAX_COMMAND_ARGS
        && command
            .iter()
            .all(|a| !a.is_empty() && a.len() <= MAX_ARG_BYTES && !a.contains(['\0', '\r', '\n']))
        && (command[0].starts_with('/') || !command[0].contains('/'))
}

impl HealthCheck {
    /// Checks `command` (1 to 64 non-empty single-line arguments of at most 4096 bytes, executable
    /// an absolute path or bare program name) and `timeout_seconds` (1 to 120 when set).
    ///
    /// # Errors
    ///
    /// Returns [`HealthCheckError::Command`] or [`HealthCheckError::TimeoutSeconds`] when a field
    /// violates the shared contract.
    pub fn validate(&self) -> Result<(), HealthCheckError> {
        if !valid_command(&self.command) {
            return Err(HealthCheckError::Command);
        }
        if self
            .timeout_seconds
            .is_some_and(|s| !(1..=MAX_HEALTH_SECONDS).contains(&s))
        {
            return Err(HealthCheckError::TimeoutSeconds);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn validates_command_and_timeout_limits() {
        for ok in [
            HealthCheck {
                command: vec!["redis-cli".into(), "ping".into()],
                timeout_seconds: None,
            },
            HealthCheck {
                command: vec![
                    "/usr/bin/curl".into(),
                    "-fsS".into(),
                    "http://127.0.0.1".into(),
                ],
                timeout_seconds: Some(1),
            },
            HealthCheck {
                command: vec!["true".into()],
                timeout_seconds: Some(MAX_HEALTH_SECONDS),
            },
        ] {
            assert_eq!(ok.validate(), Ok(()), "{ok:?}");
        }

        for bad in [
            vec![],
            vec!["bin/check".into()],
            vec!["../check".into()],
            vec!["".into()],
            vec!["ok".into(), "a\nb".into()],
            vec!["ok".into(), "a\rb".into()],
            vec!["ok".into(), "a\0b".into()],
            vec!["ok".into(), "x".repeat(MAX_ARG_BYTES + 1)],
            vec!["a".into(); MAX_COMMAND_ARGS + 1],
        ] {
            let hc = HealthCheck {
                command: bad,
                timeout_seconds: Some(10),
            };
            assert_eq!(hc.validate(), Err(HealthCheckError::Command), "{hc:?}");
        }

        for secs in [0, MAX_HEALTH_SECONDS + 1, 300] {
            let hc = HealthCheck {
                command: vec!["/bin/true".into()],
                timeout_seconds: Some(secs),
            };
            assert_eq!(
                hc.validate(),
                Err(HealthCheckError::TimeoutSeconds),
                "timeout_seconds={secs}"
            );
        }

        // A member a newer version added is ignored: the check is stored and sent between versions.
        let newer: HealthCheck = serde_json::from_value(json!({
            "command": ["true"],
            "added_later": 1
        }))
        .unwrap();
        assert_eq!(newer.command, ["true"]);
    }
}
