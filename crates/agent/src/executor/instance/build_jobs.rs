//! How many compilers Cargo runs at once in a development container, from the container's own Incus limits.
//!
//! Conn Server's unit and every command the agent runs in the container for a task ([`super::conn::check_environment`])
//! take the number from here, so an agent's build and the task's check use the container the same way.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use orbit_incus::Local;

use super::GIB;
use super::incus::incus_error;

/// `CARGO_BUILD_JOBS` for a container with `memory_bytes` and `cpus`: what the memory holds, and never more than the
/// CPUs.
pub(crate) fn cargo_build_jobs(memory_bytes: u64, cpus: u64) -> u64 {
    let jobs = match memory_bytes / GIB {
        0..12 => 2,
        12..16 => 4,
        16..20 => 6,
        _ => 8,
    };
    jobs.clamp(1, cpus.max(1))
}

/// [`cargo_build_jobs`] for a container whose effective configuration, its profiles' keys included, is `config`.
///
/// # Errors
///
/// `instance.limits_unreadable` when `limits.memory` or `limits.cpu` is missing or is not the size and the count Orbit
/// writes. A guess would hide a container that lost its limits.
pub(crate) fn from_config(config: &BTreeMap<String, String>) -> Result<u64, String> {
    let limit = |key: &str, parse: fn(&str) -> Option<u64>| {
        config
            .get(key)
            .and_then(|value| parse(value))
            .filter(|n| *n > 0)
            .ok_or_else(|| {
                format!("instance.limits_unreadable: the container's {key} is missing or invalid")
            })
    };
    Ok(cargo_build_jobs(
        limit("limits.memory", orbit_incus::parse_size_bytes)?,
        limit("limits.cpu", |value| value.parse().ok())?,
    ))
}

/// [`from_config`] of the container `name` as Incus holds it now.
pub(super) fn read(client: &Local, project: &str, name: &str) -> Result<u64, String> {
    #[derive(serde::Deserialize)]
    struct Container {
        expanded_config: BTreeMap<String, String>,
    }
    let container: Container = client
        .query(
            &format!("/1.0/instances/{name}?project={project}"),
            Instant::now() + Duration::from_secs(30),
        )
        .map_err(incus_error)?;
    from_config(&container.expanded_config)
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn limits(memory: &str, cpus: &str) -> BTreeMap<String, String> {
        [("limits.memory", memory), ("limits.cpu", cpus)]
            .map(|(key, value)| (key.to_owned(), value.to_owned()))
            .into()
    }

    #[test]
    fn cargo_build_jobs_follow_memory_and_never_exceed_the_cpus() {
        for (memory, cpus, jobs) in [
            ("8GiB", "4", 2),
            ("12GiB", "8", 4),
            ("16GiB", "8", 6),
            ("24GiB", "8", 8),
            ("24GiB", "4", 4),
            ("8GiB", "1", 1),
            // Each side of every threshold.
            ("12287MiB", "8", 2),
            ("16383MiB", "8", 4),
            ("20479MiB", "8", 6),
            ("20GiB", "8", 8),
            ("1TiB", "16", 8),
            ("512MiB", "2", 2),
        ] {
            assert_eq!(
                from_config(&limits(memory, cpus)),
                Ok(jobs),
                "{memory} {cpus}"
            );
        }
        assert_eq!(cargo_build_jobs(24 * GIB, 0), 1);
    }

    #[test]
    fn a_container_without_readable_limits_is_an_error_and_no_guess() {
        let full = limits("8GiB", "4");
        for key in ["limits.memory", "limits.cpu"] {
            let mut missing = full.clone();
            missing.remove(key);
            let error = from_config(&missing).unwrap_err();
            assert!(
                error.starts_with("instance.limits_unreadable: ") && error.contains(key),
                "{error}"
            );
        }
        for (memory, cpus) in [("50%", "4"), ("0GiB", "4"), ("8GiB", "0"), ("8GiB", "0-3")] {
            assert!(
                from_config(&limits(memory, cpus)).is_err(),
                "{memory} {cpus}"
            );
        }
    }

    #[test]
    fn a_read_takes_the_effective_limits_of_the_container() {
        let fake = orbit_incus::fake::Fake::new();
        let client = Local::at(&fake.socket());
        fake.insert(
            "/1.0/instances/instance-7?project=orbit-nested",
            serde_json::json!({
                "config": {"limits.cpu": "8"},
                "expanded_config": {"limits.cpu": "8", "limits.memory": "16GiB"},
            }),
        );
        assert_eq!(read(&client, "orbit-nested", "instance-7"), Ok(6));
        assert!(read(&client, "orbit-nested", "instance-8").is_err());
    }
}
