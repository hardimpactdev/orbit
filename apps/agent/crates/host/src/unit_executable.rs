use std::fs::{File, Metadata};
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::{invalid, strings, Failure, System};

const MAX_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    unit: String,
    budget_ms: u64,
    max_bytes: u64,
    #[serde(default)]
    expect_invocation: String,
}

#[derive(Debug, PartialEq, Eq)]
struct Invocation {
    active_state: String,
    id: String,
    pid: u32,
}

fn failed(detail: impl ToString) -> Failure {
    Failure::new("unit.executable_unreadable", detail.to_string())
}

impl Invocation {
    fn parse(output: &str) -> Option<Self> {
        let property = |name| {
            let mut values = output.lines().filter_map(|line| {
                let (key, value) = line.split_once('=')?;
                (key == name).then_some(value)
            });
            let value = values.next()?;
            values.next().is_none().then_some(value)
        };
        let active_state = property("ActiveState")?;
        let id = property("InvocationID")?;
        let pid = property("MainPID")?.parse().ok()?;
        (active_state == "active" && crate::guest_task::invocation_id(id) && pid != 0).then(|| {
            Self {
                active_state: active_state.into(),
                id: id.into(),
                pid,
            }
        })
    }
}

/// Read the SHA-256 of the current executable of one active service's MainPID.
///
/// # Errors
///
/// Refuses invalid input, an unavailable or changing invocation or executable, and reads beyond the time or size limit.
pub fn unit_executable_read(system: &impl System, input: &Value) -> Result<String, Failure> {
    if !input.is_object()
        || input
            .get("expect_invocation")
            .is_some_and(|id| !id.as_str().is_some_and(crate::guest_task::invocation_id))
    {
        return Err(invalid("unit executable read"));
    }
    let input: Input = crate::parse(input)?;
    if !crate::unit_once::plain(&input.unit)
        || !input.unit.ends_with(".service")
        || !(1_000..=300_000).contains(&input.budget_ms)
        || !(1..=MAX_BYTES).contains(&input.max_bytes)
    {
        return Err(invalid("unit executable read"));
    }

    let deadline = Instant::now() + Duration::from_millis(input.budget_ms);
    let observe = || {
        let exit = system
            .run_for(
                remaining(deadline)?,
                &strings(&[
                    "/usr/bin/systemctl",
                    "show",
                    "--property=ActiveState",
                    "--property=InvocationID",
                    "--property=MainPID",
                    "--",
                    &input.unit,
                ]),
            )
            .map_err(failed)?;
        if exit.code != Some(0) {
            return Err(failed("systemctl show failed"));
        }
        let output = std::str::from_utf8(&exit.stdout).map_err(failed)?;
        Invocation::parse(output).ok_or_else(|| failed("no unambiguous active MainPID"))
    };

    let first = observe()?;
    if !input.expect_invocation.is_empty() && first.id != input.expect_invocation {
        return Err(failed("invocation differs from expected invocation"));
    }

    // A held proc directory identifies the original process even if Linux reuses its PID.
    let process = File::open(format!("/proc/{}", first.pid)).map_err(failed)?;
    let path = format!("/proc/self/fd/{}/exe", process.as_raw_fd());
    let mut executable = File::open(&path).map_err(failed)?;
    let before = executable.metadata().map_err(failed)?;
    if !before.is_file() || before.len() > input.max_bytes {
        return Err(failed(
            "executable exceeds the size limit or is not a regular file",
        ));
    }
    let digest = hash(&mut executable, input.max_bytes, deadline)?;
    if first != observe()?
        || fingerprint(&before) != fingerprint(&std::fs::metadata(path).map_err(failed)?)
    {
        return Err(failed("invocation or executable changed during the read"));
    }
    remaining(deadline)?;
    Ok(json!({
        "active_state": first.active_state, "invocation_id": first.id,
        "main_pid": first.pid, "sha256": digest,
    })
    .to_string())
}

fn remaining(deadline: Instant) -> Result<Duration, Failure> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|left| *left >= Duration::from_millis(1))
        .ok_or_else(|| failed("executable read timed out"))
}

fn fingerprint(metadata: &Metadata) -> (u64, u64, u64, i64, i64) {
    (
        metadata.dev(),
        metadata.ino(),
        metadata.len(),
        metadata.ctime(),
        metadata.ctime_nsec(),
    )
}

fn hash(reader: impl Read, max_bytes: u64, deadline: Instant) -> Result<String, Failure> {
    let mut reader = reader.take(max_bytes + 1);
    let mut buffer = [0; 32 * 1024];
    let mut digest = Sha256::new();
    loop {
        remaining(deadline)?;
        let count = reader.read(&mut buffer).map_err(failed)?;
        if reader.limit() == 0 {
            return Err(failed("executable exceeds the size limit"));
        }
        if count == 0 {
            return Ok(format!("{:x}", digest.finalize()));
        }
        digest.update(&buffer[..count]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_one_active_invocation_with_a_main_pid() {
        let output =
            "ActiveState=active\nInvocationID=0123456789abcdef0123456789abcdef\nMainPID=42\n";
        assert_eq!(Invocation::parse(output).unwrap().pid, 42);
        assert!(Invocation::parse(&output.replace("active", "inactive")).is_none());
        assert!(Invocation::parse(&output.replace("42", "0")).is_none());
        assert!(Invocation::parse(&format!("{output}MainPID=43\n")).is_none());
        assert!(Invocation::parse("ActiveState=active\nMainPID=42\n").is_none());
    }

    #[test]
    fn hash_enforces_byte_and_time_limits() {
        let deadline = Instant::now() + Duration::from_secs(5);
        assert_eq!(
            hash(&b"abc"[..], 3, deadline).unwrap(),
            crate::sha256(b"abc")
        );
        assert!(hash(&b"abc"[..], 2, deadline).is_err());
        assert!(hash(&b"abc"[..], 3, Instant::now()).is_err());
    }
}
