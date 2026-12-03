//! `instance.stop`: a copy whose create failed stops and stays, for a retry or a destroy.

use serde::Deserialize;
use serde_json::Value;
use std::time::Duration;

use crate::{Failure, Incus, System};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct StopInput {
    project: String,
    name: String,
}

/// Stops a running copy with a 30-second graceful shutdown, then forces it off if it remains running.
/// A copy that is not running, or no longer exists, is left as it is.
///
/// # Errors
///
/// `instance.stop_input_invalid` or `instance.stop_failed`.
pub fn stop(system: &impl System, input: &Value) -> Result<u32, Failure> {
    let input: StopInput = serde_json::from_value(input.clone()).map_err(|error| Failure::new("instance.stop_input_invalid", error.to_string()))?;
    if !crate::name(&input.project) || !crate::name(&input.name) {
        return Err(Failure::new("instance.stop_input_invalid", "project or name is not a name"));
    }
    let incus = Incus { system, code: "instance.stop_failed" };
    let url = format!("/1.0/instances/{}?project={}", input.name, input.project);
    let running = || incus.query(&url).map(|copy| copy.is_some_and(|copy| copy["status"] == "Running"));
    if !running()? {
        return Ok(0);
    }
    let run = |seconds, flags: &[&str]| {
        let argv = [crate::INCUS, "--project", &input.project, "stop"]
            .into_iter().chain(flags.iter().copied()).chain([input.name.as_str()])
            .map(str::to_owned).collect::<Vec<_>>();
        system.run_for(Duration::from_secs(seconds), &argv, None)
    };
    if run(32, &["--timeout", "30"]).is_err() && running()? {
        run(15, &["--force"]).map_err(|detail| Failure::new(incus.code, format!("forced stop failed: {detail}")))?;
    }
    Ok(1)
}
