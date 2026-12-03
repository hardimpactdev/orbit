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
    let read = || incus.query(&url);
    if !read()?.is_some_and(|copy| copy["status"] == "Running") {
        return Ok(0);
    }
    let run = |seconds, flags: &[&str]| {
        let argv = [crate::INCUS, "--project", &input.project, "stop"]
            .into_iter().chain(flags.iter().copied()).chain([input.name.as_str()])
            .map(str::to_owned).collect::<Vec<_>>();
        system.run_for(Duration::from_secs(seconds), &argv, None)
    };
    if let Err(detail) = run(32, &["--timeout", "30"]) {
        match read()?.as_ref().and_then(|copy| copy["status"].as_str()) {
            None | Some("Stopped") => {}
            Some("Running" | "Stopping") => {
                run(15, &["--force"]).map_err(|detail| Failure::new(incus.code, format!("forced stop failed: {detail}")))?;
            }
            _ => return Err(Failure::new(incus.code, format!("graceful stop failed: {detail}"))),
        }
    }
    Ok(1)
}
