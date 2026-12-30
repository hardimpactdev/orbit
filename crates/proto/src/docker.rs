//! The Docker names, references and mount paths Orbit accepts. The Hub checks a docker Process with these at
//! admission and `orbit-docker` checks each request with them on the node, so a spec the Hub takes is one the agent
//! takes too.

use std::collections::BTreeMap;

/// Agent order discriminator. Agents predating confinement refuse this shape.
pub const CONFINED_RUNTIME: &str = "docker-confined";

/// OCI annotation carrying an immutable Process policy.
pub const EGRESS_ANNOTATION: &str = "dev.orbit.process.egress";

/// Outbound connections an ordinary Docker Process may initiate.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct EgressGrant {
    pub destination: EgressDestination,
    pub protocol: EgressProtocol,
    pub port: std::num::NonZeroU16,
}

#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum EgressDestination {
    Address(std::net::Ipv4Addr),
    Public(PublicIpv4),
}

#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub enum PublicIpv4 {
    #[serde(rename = "public")]
    Public,
}

#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum EgressProtocol {
    Tcp,
    Udp,
}

pub fn valid_egress(grants: &[EgressGrant]) -> bool {
    grants.len() <= 32
        && grants.iter().all(|grant| match grant.destination {
            EgressDestination::Public(_) => true,
            EgressDestination::Address(ip) => {
                !ip.is_multicast()
                    && !ip.is_broadcast()
                    && !ip.is_loopback()
                    && !ip.is_link_local()
                    && ip.octets()[0] != 0
            }
        })
}

/// The most arguments a container command may carry.
pub const MAX_COMMAND_ARGS: usize = 64;
/// The most bytes one container command argument may carry.
pub const MAX_COMMAND_ARG_BYTES: usize = 4096;

/// Whether `command` can replace an image's `CMD`: 1 to 64 literal single-line arguments of at most 4096 bytes, the
/// first not empty. The image's `ENTRYPOINT` decides what the arguments mean, so the first may be a subcommand, a flag
/// or a relative path, and a later one may be empty.
pub fn valid_command(command: &[String]) -> bool {
    command.first().is_some_and(|first| !first.is_empty())
        && command.len() <= MAX_COMMAND_ARGS
        && command
            .iter()
            .all(|arg| arg.len() <= MAX_COMMAND_ARG_BYTES && !arg.contains(['\0', '\r', '\n']))
}

/// Startup configuration supplied by an extension for a trusted Docker image.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DockerStartup {
    /// A command override for the image's entrypoint.
    pub command: Option<Vec<String>>,
    /// Non-secret configuration files, copied to absolute container paths before startup.
    pub files: BTreeMap<String, String>,
    /// Use the host network, for workloads that bind directly to a private host address.
    pub host_network: bool,
    /// Allow a trusted image to inspect host resources through a read-only mount.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_inspection: Option<HostInspection>,
    /// Override Docker's own `HEALTHCHECK` test command (`CMD`), inheriting image timing settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub healthcheck_command: Option<Vec<String>>,
    /// A program of the image, with its arguments, that accepts `files` before a container with them takes the place of
    /// another. It runs in a container of its own, without a network and without the Process's volumes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check_command: Option<Vec<String>>,
}

/// Where Docker mounts a monitored host's filesystem inside a trusted container.
pub const HOST_ROOT: &str = "/rootfs";

/// The host namespace a trusted image needs alongside the read-only root mount.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostInspection {
    /// Host PID namespace for filesystem and OS statistics.
    Filesystem,
    /// Host cgroup namespace for workload statistics.
    Cgroups,
}

impl DockerStartup {
    /// Whether the files are safe absolute paths and fit in a small configuration payload.
    pub fn valid_files(&self) -> bool {
        self.files.len() <= 32
            && self.files.values().map(String::len).sum::<usize>() <= 128 * 1024
            && self
                .files
                .keys()
                .all(|path| path_ok(path) && !path.contains('\0'))
    }

    /// Whether the optional check of `files` is a valid exec-form command.
    pub fn valid_check(&self) -> bool {
        self.check_command
            .as_deref()
            .is_none_or(crate::health_check::valid_command)
    }

    /// Whether the optional Docker `HEALTHCHECK` command is a valid exec-form command.
    pub fn valid_healthcheck(&self) -> bool {
        self.healthcheck_command
            .as_deref()
            .is_none_or(crate::health_check::valid_command)
    }
}

/// The longest container or volume name.
const NAME_MAX: usize = 128;

/// A container or volume name: an ASCII letter or digit, then up to 127 letters, digits, `_`, `.` or `-`.
pub fn name_ok(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= NAME_MAX
        && bytes[0].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// A repository name: a registry and path Docker can pull, with no tag and no digest. Only the first segment may hold a
/// `:`, and only before a numeric registry port.
pub fn repository_ok(name: &str) -> bool {
    if name.is_empty()
        || name.len() > 255
        || name.contains("..")
        || name.contains("//")
        || name.contains('@')
    {
        return false;
    }
    let mut first = true;
    for segment in name.split('/') {
        if segment.is_empty()
            || segment.starts_with(['.', '-', '_'])
            || segment.ends_with(['.', '-', '_'])
        {
            return false;
        }
        let body = if first {
            match segment.split_once(':') {
                Some((host, port))
                    if !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit()) =>
                {
                    host
                }
                Some(_) => return false,
                None => segment,
            }
        } else if segment.contains(':') {
            return false;
        } else {
            segment
        };
        if body.is_empty()
            || !body
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        {
            return false;
        }
        first = false;
    }
    true
}

/// `sha256:` and 64 lower-case hex digits.
pub fn digest_ok(digest: &str) -> bool {
    let Some(hex) = digest.strip_prefix("sha256:") else {
        return false;
    };
    hex.len() == 64
        && hex
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

/// `repository@sha256:` and 64 lower-case hex digits. The repository has no tag.
pub fn reference_ok(image: &str) -> bool {
    let Some((name, digest)) = image.rsplit_once('@') else {
        return false;
    };
    repository_ok(name) && digest_ok(digest)
}

/// A Docker tag: a letter, digit or `_`, then up to 127 letters, digits, `_`, `.` or `-`.
fn tag_ok(tag: &str) -> bool {
    let bytes = tag.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 128
        && (bytes[0].is_ascii_alphanumeric() || bytes[0] == b'_')
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// The pinned reference for `image`, `repository@sha256:<64 hex>`, or `None` when it is not pinned. A tag before the
/// digest (`redis:7-alpine@sha256:…`) is dropped: Docker pulls by the digest alone and ignores such a tag, so the
/// reference without it names the same image.
pub fn pinned_reference(image: &str) -> Option<String> {
    let (name, digest) = image.rsplit_once('@')?;
    // A tag lives in the last path segment; a `:` in an earlier one is a registry port.
    let (path, last) = match name.rsplit_once('/') {
        Some((path, last)) => (Some(path), last),
        None => (None, name),
    };
    let last = match last.split_once(':') {
        Some((repository, tag)) if tag_ok(tag) => repository,
        Some(_) => return None,
        None => last,
    };
    let repository = match path {
        Some(path) => format!("{path}/{last}"),
        None => last.to_owned(),
    };
    let pinned = format!("{repository}@{digest}");
    reference_ok(&pinned).then_some(pinned)
}

/// A mount path: absolute, with no whitespace and no empty, `.` or `..` segment (so no trailing `/`), and not `/` alone.
pub fn path_ok(path: &str) -> bool {
    path.starts_with('/')
        && path != "/"
        && !path.chars().any(char::is_whitespace)
        && !path
            .split('/')
            .skip(1)
            .any(|part| part.is_empty() || part == "." || part == "..")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn digest() -> String {
        format!("sha256:{}", "a".repeat(64))
    }

    #[test]
    fn a_pinned_reference_drops_a_tag_docker_ignores() {
        let d = digest();
        for (image, pinned) in [
            (format!("redis@{d}"), format!("redis@{d}")),
            (format!("redis:7-alpine@{d}"), format!("redis@{d}")),
            (
                format!("ghcr.io/acme/web:1.2@{d}"),
                format!("ghcr.io/acme/web@{d}"),
            ),
            (
                format!("registry.local:5000/acme/web@{d}"),
                format!("registry.local:5000/acme/web@{d}"),
            ),
            (
                format!("registry.local:5000/web:v2@{d}"),
                format!("registry.local:5000/web@{d}"),
            ),
        ] {
            assert_eq!(pinned_reference(&image), Some(pinned.clone()), "{image}");
            assert!(reference_ok(&pinned), "{pinned}");
        }
        for bad in [
            "redis:7".to_owned(),
            format!("redis@sha256:{}", "A".repeat(64)),
            format!("redis:@{d}"),
            format!("redis:-x@{d}"),
            format!("registry.local:port/web@{d}"),
            format!("a:b:c@{d}"),
            format!("acme/web:1/x@{d}"),
            format!("Redis@{d}x"),
            format!("@{d}"),
        ] {
            assert_eq!(pinned_reference(&bad), None, "{bad}");
        }
    }

    #[test]
    fn a_container_command_is_literal_argv_within_the_limits() {
        let argv = |args: &[&str]| args.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>();
        for good in [
            argv(&["serve"]),
            argv(&["--config", "/etc/app.toml"]),
            argv(&["bin/x", "", "$HOME; `id`", "a b"]),
            vec!["a".repeat(MAX_COMMAND_ARG_BYTES)],
            vec!["a".to_owned(); MAX_COMMAND_ARGS],
        ] {
            assert!(valid_command(&good), "{good:?}");
        }
        for bad in [
            vec![],
            argv(&["", "serve"]),
            argv(&["serve", "a\nb"]),
            argv(&["serve", "a\rb"]),
            argv(&["serve\0"]),
            vec!["a".repeat(MAX_COMMAND_ARG_BYTES + 1)],
            vec!["a".to_owned(); MAX_COMMAND_ARGS + 1],
        ] {
            assert!(!valid_command(&bad), "{bad:?}");
        }
    }

    #[test]
    fn mount_paths_and_names_follow_dockers_rules() {
        for good in ["/data", "/srv/app/storage", "/a.b/c-d_e"] {
            assert!(path_ok(good), "{good}");
        }
        for bad in [
            "/", "data", "/data/", "/a b", "/a//b", "/a/./b", "/a/../b", "",
        ] {
            assert!(!path_ok(bad), "{bad}");
        }
        assert!(name_ok("redis-data"));
        assert!(name_ok(&"a".repeat(128)));
        for bad in ["", "-x", "a b", "a/b", &"a".repeat(129)] {
            assert!(!name_ok(bad), "{bad}");
        }
    }

    #[test]
    fn docker_startup_healthcheck_command_is_optional_and_validated() {
        let plain = DockerStartup {
            command: None,
            files: BTreeMap::new(),
            host_network: true,
            host_inspection: Some(HostInspection::Cgroups),
            healthcheck_command: None,
            check_command: None,
        };
        let wire = serde_json::to_value(&plain).unwrap();
        // A container that was made before these existed keeps the hash of its spec.
        assert!(wire.get("healthcheck_command").is_none(), "{wire}");
        assert!(wire.get("check_command").is_none(), "{wire}");
        assert!(plain.valid_healthcheck() && plain.valid_check());
        let decoded: DockerStartup = serde_json::from_value(wire).unwrap();
        assert_eq!(decoded, plain);

        let with_hc = DockerStartup {
            healthcheck_command: Some(vec![
                "wget".into(),
                "-q".into(),
                "-O".into(),
                "/dev/null".into(),
                "http://10.44.0.3:19102/healthz".into(),
            ]),
            ..plain.clone()
        };
        assert!(with_hc.valid_healthcheck());
        let wire = serde_json::to_value(&with_hc).unwrap();
        assert_eq!(
            serde_json::from_value::<DockerStartup>(wire).unwrap(),
            with_hc
        );

        for bad in [
            vec![],
            vec!["../wget".into()],
            vec!["wget".into(), "http://10.44.0.3:19102/healthz\n".into()],
        ] {
            let invalid = DockerStartup {
                healthcheck_command: Some(bad.clone()),
                ..plain.clone()
            };
            assert!(!invalid.valid_healthcheck(), "{invalid:?}");
            let invalid = DockerStartup {
                check_command: Some(bad),
                ..plain.clone()
            };
            assert!(!invalid.valid_check(), "{invalid:?}");
        }
    }
}
