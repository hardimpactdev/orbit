//! Docker Processes: the members Orbit's `StoreProcessRequest` takes for `runtime: docker`, checked once for
//! process:create and process:update, and turned into the agent's `process.create` and `process.update` params
//! (`dev/upgrade-contract.md`).
//!
//! The image is the version, so it must be pinned (`repository@sha256:<64 hex>`). An optional
//! `command` replaces the image's `CMD` with literal arguments; the image's `ENTRYPOINT` always stays. Extensions can
//! supply typed startup configuration instead. A docker Process runs on the node itself, never in an Instance.

use orbit_proto::docker as docker_rules;
use serde_json::{Map, Value, json};

use crate::validation::Errors;

/// The spec members a docker Process stores.
pub const SPEC_KEYS: &[&str] = &[
    "image",
    "command",
    "environment",
    "ports",
    "egress",
    "volumes",
    "restart_policy",
    "restart_on_deploy",
    "health_check",
];

/// Members only a systemd Process takes.
pub const SYSTEMD_ONLY: &[&str] = &["working_directory", "user", "required_mount_paths"];

/// Orbit's restart policies; `never` is Docker's `no`, and Docker has no `on-failure` without a count here.
const RESTART_POLICIES: &[&str] = &["never", "always", "unless-stopped"];

/// A TCP port published by a Docker Process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
pub struct Binding {
    pub host_ip: std::net::Ipv4Addr,
    pub host_port: u16,
    pub container_port: u16,
}

/// Parses `[host_ip:]host_port:container_port[/tcp]`. An omitted host address binds only to loopback.
pub fn port(spec: &str) -> Option<Binding> {
    let spec = spec.strip_suffix("/tcp").unwrap_or(spec);
    let (listen, container) = spec.rsplit_once(':')?;
    let (ip, host) = listen.split_once(':').unwrap_or(("127.0.0.1", listen));
    let num = |p: &str| p.parse::<u16>().ok().filter(|p| *p > 0);
    Some(Binding {
        host_ip: ip.parse().ok()?,
        host_port: num(host)?,
        container_port: num(container)?,
    })
}

pub fn bindings(spec: &Map<String, Value>) -> impl Iterator<Item = Binding> + '_ {
    spec.get("ports")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|value| port(value.as_str()?))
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
    let kind = if source.starts_with('/') {
        "bind"
    } else {
        "volume"
    };
    let source_ok = match kind {
        "bind" => docker_rules::path_ok(source),
        _ => docker_rules::name_ok(source),
    };
    (source_ok && docker_rules::path_ok(target))
        .then(|| json!({"type": kind, "source": source, "target": target, "read_only": read_only}))
}

/// Checks a docker Process's whole spec: its members and their values. A pinned image with a tag before its digest is
/// stored without the tag, the reference Docker pulls.
pub fn check(e: &mut Errors, spec: &mut Map<String, Value>) {
    for key in SYSTEMD_ONLY {
        if spec.get(*key).is_some_and(|v| !v.is_null()) {
            e.add(*key, "is allowed only for systemd");
        }
    }
    match spec
        .get("image")
        .and_then(Value::as_str)
        .and_then(docker_rules::pinned_reference)
    {
        Some(pinned) => {
            spec.insert("image".into(), json!(pinned));
        }
        None => e.add(
            "image",
            "is required and must be pinned: repository@sha256:<64 lowercase hex>",
        ),
    }
    if let Some(command) = spec.get("command")
        && !serde_json::from_value::<Vec<String>>(command.clone())
            .is_ok_and(|command| docker_rules::valid_command(&command))
    {
        e.add(
            "command",
            "must be a list of 1 to 64 arguments of at most 4096 bytes without line breaks, the first not empty; leave \
             it out or send null to run the image's own CMD",
        );
    }
    if let Some(env) = spec.get("environment") {
        super::check_environment(e, env);
    }
    if let Some(value) = spec.get("egress")
        && !serde_json::from_value::<Vec<docker_rules::EgressGrant>>(value.clone())
            .is_ok_and(|grants| docker_rules::valid_egress(&grants))
    {
        e.add(
            "egress",
            "Provide up to 32 IPv4 destination, protocol and port grants.",
        );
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
            let mounts: Option<Vec<Value>> = volumes.iter().map(mount).collect();
            match mounts {
                None => e.add(
                    "volumes",
                    "each volume is {source, target, read_only}: an absolute path or a volume name of at most 128 \
                     letters, digits, `_`, `.` or `-`, then an absolute target; paths have no spaces, no trailing `/`, \
                     and are not `/`",
                ),
                Some(mounts) => {
                    let mut targets = std::collections::BTreeSet::new();
                    if !mounts
                        .iter()
                        .all(|m| targets.insert(m["target"].as_str().unwrap_or_default().to_owned()))
                    {
                        e.add("volumes", "each volume needs its own target");
                    }
                }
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
        super::check_health_check(e, "health_check", h);
    }
}

/// The agent's docker params for a stored spec: pinned image, command, environment, mounts, ports, restart policy and health
/// check. They hold environment values: never log them.
pub fn agent_spec(spec: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert("runtime".into(), json!("docker"));
    if let Some(grants) = spec.get("egress") {
        out.insert("egress".into(), grants.clone());
        out.insert("runtime".into(), json!(docker_rules::CONFINED_RUNTIME));
    }
    if let Some(image) = spec.get("image") {
        out.insert("image".into(), image.clone());
    }
    if let Some(command) = spec.get("command") {
        out.insert("command".into(), command.clone());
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
    out.insert("ports".into(), json!(bindings(spec).collect::<Vec<_>>()));
    out.insert("mounts".into(), json!(list("volumes", mount)));
    if let Some(policy) = spec.get("restart_policy").and_then(Value::as_str) {
        let policy = if policy == "never" { "no" } else { policy };
        out.insert("restart_policy".into(), json!(policy));
    }
    if let Some(h) = spec.get("health_check").filter(|v| !v.is_null()) {
        out.insert("health_check".into(), h.clone());
    }
    if let Some(startup) = spec.get("startup") {
        out.insert("startup".into(), startup.clone());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orbit_ports_and_volumes_become_the_agents_shape() {
        assert_eq!(
            json!(port("6379:6379")),
            json!({"host_ip": "127.0.0.1", "host_port": 6379, "container_port": 6379})
        );
        assert_eq!(
            json!(port("10.0.0.5:8080:80/tcp")),
            json!({"host_ip": "10.0.0.5", "host_port": 8080, "container_port": 80})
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
        assert!(docker_rules::pinned_reference(&image).is_some());
        assert!(docker_rules::pinned_reference("redis:7").is_none());
        assert!(
            docker_rules::pinned_reference(&format!("redis@sha256:{}", "A".repeat(64))).is_none()
        );
        let spec = json!({"image": image, "environment": {"P": "secret-value"}, "ports": ["6379:6379"],
            "volumes": [{"source": "data", "target": "/data"}], "restart_policy": "never"});
        let out = agent_spec(spec.as_object().unwrap());
        assert_eq!(out["runtime"], "docker");
        assert_eq!(out["restart_policy"], "no");
        assert_eq!(out["ports"][0]["host_port"], 6379);
        assert_eq!(out["mounts"][0]["type"], "volume");
        let mut e = Errors::default();
        check(&mut e, &mut spec.as_object().unwrap().clone());
        assert!(e.finish().is_ok());
        let mut e = Errors::default();
        check(
            &mut e,
            &mut json!({"image": "redis:7", "command": [], "user": "nobody", "restart_policy": "on-failure"})
                .as_object()
                .unwrap()
                .clone(),
        );
        let err = format!("{:?}", e.finish().unwrap_err());
        for field in ["image", "command", "user", "restart_policy"] {
            assert!(err.contains(field), "{field}: {err}");
        }
    }

    /// Admission takes exactly what the agent's Docker rules take: a spec the Hub accepts is never one the agent
    /// refuses after the Process is recorded.
    #[test]
    fn images_and_volumes_follow_the_agents_docker_rules() {
        let digest = format!("sha256:{}", "a".repeat(64));
        let checked = |spec: Value| {
            let mut spec = spec.as_object().unwrap().clone();
            let mut e = Errors::default();
            check(&mut e, &mut spec);
            e.finish().map(|()| spec).map_err(|e| format!("{e:?}"))
        };
        // A tag before the digest is dropped: Docker pulls by the digest alone.
        let spec = checked(json!({"image": format!("redis:7-alpine@{digest}")})).unwrap();
        assert_eq!(spec["image"], format!("redis@{digest}"));
        let spec = checked(json!({"image": format!("registry.local:5000/web@{digest}")})).unwrap();
        assert_eq!(spec["image"], format!("registry.local:5000/web@{digest}"));
        for image in [
            format!("redis:@{digest}"),
            format!("registry.local:port/web@{digest}"),
            format!("acme/web:1/x@{digest}"),
        ] {
            assert!(checked(json!({"image": image})).is_err(), "{image}");
        }
        let image = format!("redis@{digest}");
        assert!(
            checked(json!({"image": image, "volumes": [
                {"source": "redis-data", "target": "/data"},
                {"source": "/srv/conf", "target": "/etc/app", "read_only": true},
            ]}))
            .is_ok()
        );
        for volumes in [
            json!([{"source": "data", "target": "/data/"}]),
            json!([{"source": "/srv/conf/", "target": "/etc/app"}]),
            json!([{"source": "data", "target": "/my data"}]),
            json!([{"source": "/srv/my conf", "target": "/etc/app"}]),
            json!([{"source": "data", "target": "/"}]),
            json!([{"source": "my data", "target": "/data"}]),
            json!([{"source": "a".repeat(129), "target": "/data"}]),
            json!([{"source": "a", "target": "/data"}, {"source": "b", "target": "/data"}]),
        ] {
            let err = checked(json!({"image": image, "volumes": volumes})).unwrap_err();
            assert!(err.contains("volumes"), "{volumes}: {err}");
        }
    }

    #[test]
    fn a_command_is_literal_argv_and_reaches_the_agent_as_given() {
        let image = format!("redis@sha256:{}", "a".repeat(64));
        let checked = |command: Value| {
            let mut spec = Map::from_iter([
                ("image".to_owned(), json!(image)),
                ("command".to_owned(), command),
            ]);
            let mut e = Errors::default();
            check(&mut e, &mut spec);
            e.finish().map(|()| agent_spec(&spec))
        };
        for good in [
            json!(["serve"]),
            json!(["--config", "/etc/app.toml"]),
            json!(["bin/x", "", "$HOME; `id`"]),
            json!(vec!["a"; 64]),
            json!(["a".repeat(4096)]),
        ] {
            assert_eq!(checked(good.clone()).unwrap()["command"], good);
        }
        for bad in [
            json!([]),
            json!([""]),
            json!("serve"),
            json!(["serve", 1]),
            json!(["serve", null]),
            json!(["serve", "a\nb"]),
            json!(["serve\0"]),
            json!(vec!["a"; 65]),
            json!(["a".repeat(4097)]),
        ] {
            let err = format!("{:?}", checked(bad.clone()).unwrap_err());
            assert!(err.contains("command"), "{bad}: {err}");
        }
        let plain = json!({"image": image});
        assert!(!agent_spec(plain.as_object().unwrap()).contains_key("command"));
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
                &mut json!({"image": image, "health_check": ok})
                    .as_object()
                    .unwrap()
                    .clone(),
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
                &mut json!({"image": image, "health_check": bad})
                    .as_object()
                    .unwrap()
                    .clone(),
            );
            assert!(e.finish().is_err(), "should reject {bad}");
        }
    }
}
