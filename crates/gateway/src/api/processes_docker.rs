//! Docker Processes: the members Orbit's `StoreProcessRequest` takes for `runtime: docker`, checked once for
//! process:create and process:update, and turned into the agent's `process.create` and `process.update` params
//! (`dev/upgrade-contract.md`).
//!
//! The image is the version, so it must be pinned (`repository@sha256:<64 hex>`). The image's own command runs: the
//! agent takes no `command` for a container. A docker Process runs on the node itself, never in an Instance.

use serde_json::{Map, Value, json};

use crate::api::projects::rules::Errors;

/// The spec members a docker Process stores.
pub const SPEC_KEYS: &[&str] = &[
    "image",
    "environment",
    "ports",
    "volumes",
    "restart_policy",
    "restart_on_deploy",
    "health_check",
];

/// Members only a systemd Process takes.
pub const SYSTEMD_ONLY: &[&str] = &[
    "command",
    "working_directory",
    "user",
    "required_mount_paths",
];

/// Orbit's restart policies; `never` is Docker's `no`, and Docker has no `on-failure` without a count here.
const RESTART_POLICIES: &[&str] = &["never", "always", "unless-stopped"];

/// A pinned image: `repository@sha256:<64 lowercase hex>`, the repository in Orbit's image character set.
pub fn pinned_image(image: &str) -> bool {
    image.split_once("@sha256:").is_some_and(|(repo, digest)| {
        !repo.is_empty()
            && repo.len() <= 180
            && repo.as_bytes()[0].is_ascii_alphanumeric()
            && repo
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-/:".contains(&b))
            && digest.len() == 64
            && digest
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

/// One of Orbit's port strings, `[host_ip:]host_port:container_port[/tcp]`, as the agent's
/// `{host_ip, host_port, container_port}`. A host address defaults to 127.0.0.1, so a port is never published on every
/// address by accident. UDP is refused: the agent publishes TCP only.
pub fn port(spec: &str) -> Option<Value> {
    let spec = spec.strip_suffix("/tcp").unwrap_or(spec);
    let parts: Vec<&str> = spec.split(':').collect();
    let (ip, host, container) = match parts.as_slice() {
        [h, c] => ("127.0.0.1", *h, *c),
        [ip, h, c] => (*ip, *h, *c),
        _ => return None,
    };
    let ip: std::net::Ipv4Addr = ip.parse().ok()?;
    let num = |p: &str| p.parse::<u16>().ok().filter(|p| *p > 0);
    Some(
        json!({"host_ip": ip.to_string(), "host_port": num(host)?, "container_port": num(container)?}),
    )
}

/// One of Orbit's volumes, `{source, target, read_only}`, as the agent's mount: an absolute source is a bind mount, any
/// other a named volume.
pub fn mount(v: &Value) -> Option<Value> {
    let o = v.as_object()?;
    if o.keys()
        .any(|k| !["source", "target", "read_only"].contains(&k.as_str()))
    {
        return None;
    }
    let source = o.get("source")?.as_str()?;
    let target = o.get("target")?.as_str()?;
    let read_only = match o.get("read_only") {
        None => false,
        Some(b) => b.as_bool()?,
    };
    let path_ok = |p: &str| {
        p.len() <= 4096
            && p.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._/ -".contains(&b))
            && !p.split('/').any(|s| s == "..")
    };
    let kind = if source.starts_with('/') {
        "bind"
    } else if source
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphanumeric)
        && !source.contains('/')
    {
        "volume"
    } else {
        return None;
    };
    (path_ok(source) && target.starts_with('/') && path_ok(target))
        .then(|| json!({"type": kind, "source": source, "target": target, "read_only": read_only}))
}

/// Checks a docker Process's whole spec: its members and their values.
pub fn check(e: &mut Errors, spec: &Map<String, Value>) {
    for key in SYSTEMD_ONLY {
        if spec.get(*key).is_some_and(|v| !v.is_null()) {
            e.add(
                *key,
                "is allowed only for systemd: a container runs its image's own command",
            );
        }
    }
    if !spec
        .get("image")
        .and_then(Value::as_str)
        .is_some_and(pinned_image)
    {
        e.add(
            "image",
            "is required and must be pinned: repository@sha256:<64 lowercase hex>",
        );
    }
    if let Some(env) = spec.get("environment") {
        super::check_environment(e, env);
    }
    match spec.get("ports") {
        None | Some(Value::Null) => {}
        Some(Value::Array(ports)) if ports.len() <= 100 => {
            if !ports.iter().all(|p| p.as_str().and_then(port).is_some()) {
                e.add(
                    "ports",
                    "each port must be [host_ip:]host_port:container_port over TCP",
                );
            }
        }
        Some(_) => e.add("ports", "must be a list of at most 100 ports"),
    }
    match spec.get("volumes") {
        None | Some(Value::Null) => {}
        Some(Value::Array(volumes)) if volumes.len() <= 100 => {
            if !volumes.iter().all(|v| mount(v).is_some()) {
                e.add(
                    "volumes",
                    "each volume is {source, target, read_only}: an absolute path or a volume name, then an absolute target",
                );
            }
        }
        Some(_) => e.add("volumes", "must be a list of at most 100 volumes"),
    }
    if let Some(p) = spec.get("restart_policy").filter(|v| !v.is_null())
        && !p.as_str().is_some_and(|p| RESTART_POLICIES.contains(&p))
    {
        e.add(
            "restart_policy",
            "must be never, always or unless-stopped for docker",
        );
    }
    if spec
        .get("restart_on_deploy")
        .is_some_and(|v| !v.is_null() && !v.is_boolean())
    {
        e.add("restart_on_deploy", "must be true or false");
    }
    if let Some(h) = spec.get("health_check").filter(|v| !v.is_null()) {
        let valid = serde_json::from_value::<orbit_proto::HealthCheck>(h.clone())
            .ok()
            .is_some_and(|hc| hc.validate().is_ok());
        if !valid {
            e.add(
                "health_check",
                "is {command: 1 to 64 arguments, timeout_seconds?: 1 to 120}",
            );
        }
    }
}

/// The agent's docker params for a stored spec: pinned image, environment, mounts, ports, restart policy and health
/// check. They hold environment values: never log them.
pub fn agent_spec(spec: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert("runtime".into(), json!("docker"));
    if let Some(image) = spec.get("image") {
        out.insert("image".into(), image.clone());
    }
    if let Some(env) = spec.get("environment").filter(|v| !v.is_null()) {
        out.insert("environment".into(), env.clone());
    }
    let list = |key: &str, f: fn(&Value) -> Option<Value>| -> Vec<Value> {
        spec.get(key)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(f)
            .collect()
    };
    out.insert(
        "ports".into(),
        json!(list("ports", |p| p.as_str().and_then(port))),
    );
    out.insert("mounts".into(), json!(list("volumes", mount)));
    if let Some(policy) = spec.get("restart_policy").and_then(Value::as_str) {
        let policy = if policy == "never" { "no" } else { policy };
        out.insert("restart_policy".into(), json!(policy));
    }
    if let Some(h) = spec.get("health_check").filter(|v| !v.is_null()) {
        out.insert("health_check".into(), h.clone());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orbit_ports_and_volumes_become_the_agents_shape() {
        assert_eq!(
            port("6379:6379"),
            Some(json!({"host_ip": "127.0.0.1", "host_port": 6379, "container_port": 6379}))
        );
        assert_eq!(
            port("10.0.0.5:8080:80/tcp"),
            Some(json!({"host_ip": "10.0.0.5", "host_port": 8080, "container_port": 80}))
        );
        for bad in ["80", "1:2:3:4", "0:80", "80:80/udp", "x:80:80", "70000:80"] {
            assert_eq!(port(bad), None, "{bad}");
        }
        assert_eq!(
            mount(&json!({"source": "redis-data", "target": "/data"})),
            Some(
                json!({"type": "volume", "source": "redis-data", "target": "/data", "read_only": false})
            )
        );
        assert_eq!(
            mount(&json!({"source": "/srv/conf", "target": "/etc/app", "read_only": true}))
                .unwrap()["type"],
            "bind"
        );
        for bad in [
            json!({"source": "../x", "target": "/d"}),
            json!({"source": "v", "target": "rel"}),
            json!({"source": "/a/../b", "target": "/d"}),
            json!({"source": "v", "target": "/d", "mode": "rw"}),
        ] {
            assert_eq!(mount(&bad), None, "{bad}");
        }
    }

    #[test]
    fn the_agent_gets_pinned_docker_params() {
        let image = format!("redis@sha256:{}", "a".repeat(64));
        assert!(pinned_image(&image));
        assert!(!pinned_image("redis:7"));
        assert!(!pinned_image(&format!("redis@sha256:{}", "A".repeat(64))));
        let spec = json!({"image": image, "environment": {"P": "secret-value"}, "ports": ["6379:6379"],
            "volumes": [{"source": "data", "target": "/data"}], "restart_policy": "never"});
        let out = agent_spec(spec.as_object().unwrap());
        assert_eq!(out["runtime"], "docker");
        assert_eq!(out["restart_policy"], "no");
        assert_eq!(out["ports"][0]["host_port"], 6379);
        assert_eq!(out["mounts"][0]["type"], "volume");
        let mut e = Errors::default();
        check(&mut e, spec.as_object().unwrap());
        assert!(e.finish().is_ok());
        let mut e = Errors::default();
        check(
            &mut e,
            json!({"image": "redis:7", "command": ["/bin/true"], "restart_policy": "on-failure"})
                .as_object()
                .unwrap(),
        );
        let err = format!("{:?}", e.finish().unwrap_err());
        for field in ["image", "command", "restart_policy"] {
            assert!(err.contains(field), "{field}: {err}");
        }
    }

    #[test]
    fn health_check_matches_proto_limits() {
        let image = format!("redis@sha256:{}", "a".repeat(64));
        for ok in [
            json!({"command": ["redis-cli", "ping"], "timeout_seconds": 1}),
            json!({"command": ["/usr/bin/true"], "timeout_seconds": 120}),
            json!({"command": ["redis-cli", "ping"]}),
        ] {
            let mut e = Errors::default();
            check(
                &mut e,
                json!({"image": image, "health_check": ok})
                    .as_object()
                    .unwrap(),
            );
            assert!(e.finish().is_ok(), "should accept {ok}");
        }
        for bad in [
            json!({"command": ["redis-cli", "ping"], "timeout_seconds": 0}),
            json!({"command": ["redis-cli", "ping"], "timeout_seconds": 121}),
            json!({"command": ["redis-cli", "ping"], "timeout_seconds": 300}),
            json!({"command": ["bin/check"]}),
            json!({"command": ["../check"]}),
            json!({"command": ["ok", "bad\nline"]}),
        ] {
            let mut e = Errors::default();
            check(
                &mut e,
                json!({"image": image, "health_check": bad})
                    .as_object()
                    .unwrap(),
            );
            assert!(e.finish().is_err(), "should reject {bad}");
        }
    }
}
