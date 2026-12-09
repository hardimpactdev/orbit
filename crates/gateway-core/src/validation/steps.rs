use crate::{api::ApiError, db::instances::SetupStep};
use orbit_proto::step_limits::{self, MAX_SETUP_INPUT_BYTES, MAX_SETUP_INPUTS, normalize_input};
pub const DEFAULT_TIMEOUT: i64 = 240;
/// The longest one step of any list runs, in seconds.
pub const MAX_TIMEOUT: i64 = step_limits::MAX_TIMEOUT_SECONDS as i64;
/// The longest any whole list runs, in seconds.
pub const MAX_TOTAL_TIMEOUT: i64 = step_limits::MAX_TOTAL_SECONDS as i64;
pub const MAX_STEPS: usize = step_limits::MAX_STEPS;
pub const MAX_COMMAND: usize = 4096;
/// A step of an ordered, named list: setup, teardown and dev deploy steps.
pub trait ListStep: Clone {
    fn name(&self) -> &str;
    fn timeout(&self) -> i64;
}

impl ListStep for SetupStep {
    fn name(&self) -> &str {
        &self.name
    }
    fn timeout(&self) -> i64 {
        self.timeout_seconds
    }
}

impl ListStep for crate::db::steps::TeardownStep {
    fn name(&self) -> &str {
        &self.name
    }
    fn timeout(&self) -> i64 {
        self.timeout_seconds
    }
}

impl ListStep for crate::db::steps::DevDeployStep {
    fn name(&self) -> &str {
        &self.name
    }
    fn timeout(&self) -> i64 {
        self.timeout_seconds
    }
}

/// A step name: 1 to 63 lowercase letters, digits or inner hyphens (Orbit's lifecycle step name).
pub fn valid_name(n: &str) -> bool {
    let b = n.as_bytes();
    (1..=63).contains(&b.len())
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
        && b[0] != b'-'
        && b[b.len() - 1] != b'-'
}

pub fn check_command(c: &str) -> Result<(), ApiError> {
    if c.is_empty() || c.chars().count() > MAX_COMMAND || c.contains('\0') {
        return Err(ApiError::validation(
            "command",
            format!("must be 1 to {MAX_COMMAND} characters without NUL"),
        ));
    }
    Ok(())
}

/// At most 32 distinct paths relative to the workspace's root, without `.`, `..`, empty parts or control characters.
pub fn check_inputs(inputs: &[String]) -> Result<Vec<String>, ApiError> {
    let invalid = || {
        ApiError::validation(
            "inputs",
            format!(
                "at most {MAX_SETUP_INPUTS} distinct paths relative to the workspace, without . or .. parts"
            ),
        )
    };
    if inputs.len() > MAX_SETUP_INPUTS {
        return Err(invalid());
    }
    let mut normalized = Vec::with_capacity(inputs.len());
    for path in inputs {
        let path = normalize_input(path, MAX_SETUP_INPUT_BYTES)
            .ok_or_else(invalid)?
            .to_owned();
        if normalized.contains(&path) {
            return Err(invalid());
        }
        normalized.push(path);
    }
    Ok(normalized)
}

/// One step's timeout: 1 to 900 seconds, for every step list.
pub fn check_timeout(t: i64) -> Result<(), ApiError> {
    if !(1..=MAX_TIMEOUT).contains(&t) {
        return Err(ApiError::validation(
            "timeout_seconds",
            format!("must be between 1 and {MAX_TIMEOUT}"),
        ));
    }
    Ok(())
}

pub fn index_of<T: ListStep>(steps: &[T], name: &str, what: &str) -> Result<usize, ApiError> {
    steps
        .iter()
        .position(|s| s.name() == name)
        .ok_or_else(|| ApiError::validation(what, format!("the step {name} is unknown")))
}

/// Puts `step` before or after the named step, or at the end. `label` names the list's steps, as `setup step`.
pub fn place<T: ListStep>(
    steps: &mut Vec<T>,
    step: T,
    before: Option<&str>,
    after: Option<&str>,
    label: &str,
) -> Result<(), ApiError> {
    if steps.iter().any(|s| s.name() == step.name()) {
        return Err(ApiError::validation(
            "name",
            format!("the {label} names must be unique"),
        ));
    }
    let at = match (before, after) {
        (Some(_), Some(_)) => {
            return Err(ApiError::validation(
                "before",
                "provide only one of before or after",
            ));
        }
        (Some(b), None) => index_of(steps, b, "before")?,
        (None, Some(a)) => index_of(steps, a, "after")? + 1,
        (None, None) => steps.len(),
    };
    steps.insert(at, step);
    Ok(())
}

/// A whole step list, for every list: at most 32 steps whose timeouts total at most 3,600 seconds. `label` names the
/// list's steps, as `setup step`.
pub fn check_list(
    timeouts: impl ExactSizeIterator<Item = i64>,
    label: &str,
) -> Result<(), ApiError> {
    if timeouts.len() > MAX_STEPS {
        return Err(ApiError::validation(
            "steps",
            format!("the {label} list holds at most {MAX_STEPS} steps"),
        ));
    }
    let total: i64 = timeouts.sum();
    if total > MAX_TOTAL_TIMEOUT {
        return Err(ApiError::validation(
            "timeout_seconds",
            format!("the {label} timeouts total {total}s, more than {MAX_TOTAL_TIMEOUT}s"),
        ));
    }
    Ok(())
}
