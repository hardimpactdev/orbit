//! `docker.image.pull`: one image pulled by the tag or digest the order names, answered with the repository digest that
//! Docker holds for it: the pinned reference a container create takes.

use std::path::Path;

use base64::Engine as _;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::api::{encode, NodeSystem, API_FAILED};
use crate::container::{invalid, system, unexpected};
use crate::image::{budget, digest_ok, repository_ok};
use crate::Failure;

/// Where root's `docker login` keeps its registry credentials: the ones a root `docker pull` uses.
const DOCKER_CONFIG: &str = "/root/.docker/config.json";
/// The key Docker Hub's credential has in that file.
const DOCKER_HUB: &str = "https://index.docker.io/v1/";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PullInput {
    #[serde(default)]
    socket: Option<String>,
    /// `repository[:tag]` or `repository@sha256:` and 64 hex digits. A repository without a tag is `latest`, as
    /// `docker pull` reads it.
    image: String,
    timeout_seconds: u64,
}

/// Pulls one image by the tag or digest the order names and answers `{"changes", "reference"}`: `reference` is
/// `repository@sha256:…`, the repository digest Docker holds for the image after the pull, and `changes` is 1 when the
/// local image under that tag or digest changed. Every order asks the registry, so a moved tag pulls its new image.
///
/// The registry credential is the one root's `docker login` stored for the image's registry (`/root/.docker/config.json`,
/// `auths.<registry>.auth` or `identitytoken`), sent as `X-Registry-Auth`; with none the pull is anonymous, as `docker pull`
/// is. A credential kept by a credential helper or store is not read: that registry is refused rather than pulled
/// anonymously. No answer, failure detail or log line carries the credential.
///
/// # Errors
///
/// `docker.input_invalid` for an input outside the admitted shape; `docker.registry_auth_unsupported` when the registry's
/// credential is kept by a credential helper or store; `docker.registry_auth_invalid` for a config file or credential that
/// cannot be read; `docker.pull_failed` when the registry refuses the
/// pull; `docker.image_unpinned` when the pulled image holds no repository digest of that repository (or, for a digest
/// order, not that digest); `docker.api_failed` for another request Docker refuses or answers unexpectedly;
/// `docker.timeout` past the budget; `docker.readback_mismatch` when the image is not there after the pull.
pub fn image_pull(input: &Value) -> Result<Value, Failure> {
    pull_with_config(input, Path::new(DOCKER_CONFIG))
}

/// [`image_pull`] with the Docker config file at `config`.
pub(crate) fn pull_with_config(input: &Value, config: &Path) -> Result<Value, Failure> {
    let input: PullInput =
        serde_json::from_value(input.clone()).map_err(|error| invalid(&error.to_string()))?;
    budget(input.socket.as_deref(), input.timeout_seconds)?;
    let (name, tag) = split(&input.image).ok_or_else(|| invalid("image"))?;
    let pinned = digest_ok(tag);
    let local = format!("{name}{}{tag}", if pinned { "@" } else { ":" });
    let auth = registry_auth(config, registry_of(name))?;
    let docker = system(input.socket.as_deref(), input.timeout_seconds);
    let before = inspect(&docker, &local)?.map(|(id, _)| id);
    docker.pull_with_auth(
        &format!("/images/create?fromImage={}&tag={}", encode(name), encode(tag)),
        auth.as_deref(),
    )?;
    let Some((id, digests)) = inspect(&docker, &local)? else {
        return Err(Failure::new(
            "docker.readback_mismatch",
            format!("{local} is not present"),
        ));
    };
    let reference = digests
        .into_iter()
        .find(|held| {
            held.rsplit_once('@').is_some_and(|(repository, digest)| {
                same_repository(repository, name)
                    && repository_ok(repository)
                    && digest_ok(digest)
                    && (!pinned || digest == tag)
            })
        })
        .ok_or_else(|| {
            Failure::new(
                "docker.image_unpinned",
                format!("{local} holds no repository digest of {name}"),
            )
        })?;
    Ok(json!({"changes": u32::from(before.as_deref() != Some(id.as_str())), "reference": reference}))
}

/// The registry of a repository name as Docker reads it: a first path part with a `.` or `:`, or `localhost`; any other
/// name is on Docker Hub, and so are Docker Hub's own hosts (`docker.io`, `index.docker.io`, `registry-1.docker.io`), whose
/// credential `docker login` keeps under `https://index.docker.io/v1/`.
fn registry_of(name: &str) -> &str {
    match name.split_once('/') {
        Some(("docker.io" | "index.docker.io" | "registry-1.docker.io", _)) => DOCKER_HUB,
        Some((first, _)) if first.contains(['.', ':']) || first == "localhost" => first,
        _ => DOCKER_HUB,
    }
}

/// The `X-Registry-Auth` value for `registry` from the Docker config file, or `None` for an anonymous pull.
fn registry_auth(config: &Path, registry: &str) -> Result<Option<String>, Failure> {
    let invalid = || Failure::new("docker.registry_auth_invalid", registry.to_owned());
    let unsupported = || Failure::new("docker.registry_auth_unsupported", registry.to_owned());
    let text = match std::fs::read_to_string(config) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(invalid()),
    };
    let config: Value = serde_json::from_str(&text).map_err(|_| invalid())?;
    let keys: Vec<String> = if registry == DOCKER_HUB {
        [DOCKER_HUB, "https://index.docker.io/v1", "index.docker.io", "docker.io", "registry-1.docker.io"]
            .map(str::to_owned)
            .to_vec()
    } else {
        vec![registry.to_owned(), format!("https://{registry}"), format!("http://{registry}")]
    };
    if keys.iter().any(|key| config["credHelpers"].get(key).is_some()) {
        return Err(unsupported());
    }
    let Some(entry) = keys.iter().find_map(|key| config["auths"].get(key)) else {
        return Ok(None);
    };
    let credential = if let Some(token) = entry["identitytoken"].as_str().filter(|token| !token.is_empty()) {
        json!({"identitytoken": token, "serveraddress": registry})
    } else if let Some(auth) = entry["auth"].as_str().filter(|auth| !auth.is_empty()) {
        let pair = base64::engine::general_purpose::STANDARD.decode(auth).map_err(|_| invalid())?;
        let pair = String::from_utf8(pair).map_err(|_| invalid())?;
        let (username, password) = pair.split_once(':').ok_or_else(invalid)?;
        json!({"username": username, "password": password, "serveraddress": registry})
    } else if config["credsStore"].is_string() {
        // `docker login` with a credential store records the registry here and keeps the secret in the store.
        return Err(unsupported());
    } else {
        return Ok(None);
    };
    let bytes = serde_json::to_vec(&credential).map_err(|_| invalid())?;
    Ok(Some(base64::engine::general_purpose::URL_SAFE.encode(bytes)))
}

/// The repository and the tag or digest of an image reference, as `docker pull` splits it. Docker refuses a repository
/// name with an upper-case letter.
fn split(image: &str) -> Option<(&str, &str)> {
    if image.split(['@', ':']).next().is_some_and(|name| name.bytes().any(|byte| byte.is_ascii_uppercase())) {
        return None;
    }
    if let Some((name, digest)) = image.rsplit_once('@') {
        return (repository_ok(name) && digest_ok(digest)).then_some((name, digest));
    }
    let path = image.rfind('/').map_or(0, |slash| slash + 1);
    let (name, tag) = match image[path..].rfind(':') {
        Some(colon) => (&image[..path + colon], &image[path + colon + 1..]),
        None => (image, "latest"),
    };
    (repository_ok(name) && tag_ok(tag)).then_some((name, tag))
}

/// A tag as the registry grammar admits it: up to 128 characters of letters, digits, `_`, `.` and `-`, the first a
/// letter, a digit or `_`.
fn tag_ok(tag: &str) -> bool {
    tag.len() <= 128
        && tag
            .bytes()
            .next()
            .is_some_and(|first| first.is_ascii_alphanumeric() || first == b'_')
        && tag
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
}

/// Whether two repository names are the same repository: Docker Hub's `docker.io/` and `library/` are implied.
fn same_repository(left: &str, right: &str) -> bool {
    familiar(left) == familiar(right)
}

fn familiar(name: &str) -> &str {
    let name = name
        .strip_prefix("docker.io/")
        .or_else(|| name.strip_prefix("index.docker.io/"))
        .unwrap_or(name);
    match name.strip_prefix("library/") {
        Some(rest) if !rest.contains('/') => rest,
        _ => name,
    }
}

/// The local image's id and repository digests, or `None` when Docker holds no image under `reference`.
fn inspect(docker: &NodeSystem, reference: &str) -> Result<Option<(String, Vec<String>)>, Failure> {
    let url = format!("/images/{}/json", encode(reference));
    let answer = docker.request("GET", &url)?;
    match answer.status {
        200 => {}
        404 => return Ok(None),
        _ => return Err(unexpected(&url, &answer)),
    }
    let id = answer
        .body
        .pointer("/Id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if id.is_empty() {
        return Err(Failure::new(API_FAILED, format!("{url}: no Id")));
    }
    let digests = answer
        .body
        .pointer("/RepoDigests")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    Ok(Some((id, digests)))
}

#[cfg(test)]
mod split_tests {
    use super::{same_repository, split};

    const DIGEST: &str = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn splits_a_reference_as_docker_pull_reads_it() {
        assert_eq!(split("redis:7"), Some(("redis", "7")));
        assert_eq!(split("redis"), Some(("redis", "latest")));
        assert_eq!(split("ghcr.io/acme/app:v1.2"), Some(("ghcr.io/acme/app", "v1.2")));
        assert_eq!(split("localhost:5000/app"), Some(("localhost:5000/app", "latest")));
        assert_eq!(split("localhost:5000/app:dev"), Some(("localhost:5000/app", "dev")));
        let pinned = format!("redis@{DIGEST}");
        assert_eq!(split(&pinned), Some(("redis", DIGEST)));
        for bad in ["", "redis:", "redis:-x", "Redis:1", "ghcr.io/Acme/app:1", "redis@sha256:00", "redis:7@x", "../x:1"] {
            assert_eq!(split(bad), None, "{bad}");
        }
    }

    #[test]
    fn docker_hub_names_are_one_repository() {
        assert!(same_repository("redis", "docker.io/library/redis"));
        assert!(same_repository("library/redis", "redis"));
        assert!(same_repository("acme/app", "docker.io/acme/app"));
        assert!(!same_repository("redis", "ghcr.io/redis"));
        assert!(!same_repository("acme/app", "acme/other"));
    }
}
