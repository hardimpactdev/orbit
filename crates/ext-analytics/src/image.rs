use std::{fmt, str::FromStr, time::Duration};

use axum::http::StatusCode;
use laravel::{
    http::client::{self, PendingRequest},
    time::ToSpan,
};
use orbit_extension::{HostResult, Refusal};
use serde::Deserialize;

const REPOSITORY: &str = "ghcr.io/plausible/community-edition";
const TOKEN_URL: &str =
    "https://ghcr.io/token?service=ghcr.io&scope=repository:plausible/community-edition:pull";
const MANIFESTS: &str = "https://ghcr.io/v2/plausible/community-edition/manifests";
const MANIFEST_TYPES: &str = "application/vnd.oci.image.index.v1+json, application/vnd.docker.distribution.manifest.list.v2+json, application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.v2+json";

/// The most the registry's token answer may hold. It is one short JSON object.
const TOKEN_BODY_LIMIT: usize = 64 * 1024;

pub(super) const INITIAL_VERSION: Version = Version([3, 2, 2]);
pub(super) const INITIAL_IMAGE: &str = "ghcr.io/plausible/community-edition@sha256:f92a0d7f608187ae6163fb9a033281d0a0c1d4fcb895205676432eff82c9aec4";

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Version([u64; 3]);

impl FromStr for Version {
    type Err = ();

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let mut parts = value.split('.');
        let mut numbers = [0; 3];
        for number in &mut numbers {
            let part = parts.next().ok_or(())?;
            if !part.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err(());
            }
            *number = part.parse().map_err(|_| ())?;
        }
        if parts.next().is_some() {
            return Err(());
        }
        Ok(Self(numbers))
    }
}

impl fmt::Display for Version {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [major, minor, patch] = self.0;
        write!(out, "{major}.{minor}.{patch}")
    }
}

#[derive(Deserialize)]
struct PullToken {
    token: String,
}

/// Registry requests use no host proxy and follow no redirect; ghcr.io answers both reads directly.
fn hardened(request: PendingRequest) -> PendingRequest {
    request.configure_transport(|transport| {
        orbit_http::HardenedClient::new(Duration::from_secs(5), Duration::from_secs(10))
            .apply(transport)
    })
}

pub(super) async fn resolve(version: Version) -> HostResult<String> {
    let unavailable = || {
        Refusal::new(
            502,
            "analytics.registry_unavailable",
            "The registry could not confirm the requested Plausible version.",
        )
    };
    let grant = hardened(client::get(TOKEN_URL))
        .timeout(10.seconds())
        .ensure_successful()
        .stream()
        .await
        .map_err(|_| unavailable())?;
    let length = grant
        .header("content-length")
        .and_then(|length| length.parse().ok());
    let grant = orbit_http::read_bounded_stream(length, grant.chunks(), TOKEN_BODY_LIMIT)
        .await
        .map_err(|_| unavailable())?;
    let grant: PullToken = serde_json::from_slice(&grant).map_err(|_| unavailable())?;
    let manifest = hardened(client::head(format!("{MANIFESTS}/v{version}")))
        .token(&grant.token)
        .header("Accept", MANIFEST_TYPES)
        .timeout(10.seconds())
        .await
        .map_err(|_| unavailable())?;
    if manifest.status() == StatusCode::NOT_FOUND {
        return Err(Refusal::new(
            422,
            "analytics.version_unknown",
            format!("The registry has no Plausible {version}."),
        ));
    }
    let digest = manifest
        .header("Docker-Content-Digest")
        .filter(|digest| {
            digest.strip_prefix("sha256:").is_some_and(|hex| {
                hex.len() == 64
                    && hex
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
            })
        })
        .filter(|_| manifest.status().is_success())
        .ok_or_else(unavailable)?;
    Ok(format!("{REPOSITORY}@{digest}"))
}

#[cfg(test)]
mod tests {
    use super::{INITIAL_VERSION, Version};

    #[test]
    fn versions_are_three_numbers_and_compare_numerically() {
        assert_eq!(INITIAL_VERSION.to_string(), "3.2.2");
        assert!("3.2.10".parse::<Version>().ok() > "3.2.9".parse::<Version>().ok());
        for invalid in ["3.2", "3..1", "3.2.1.0", "v3.2.1", "3.2.+1", "3.2.1-beta"] {
            assert!(invalid.parse::<Version>().is_err(), "{invalid}");
        }
    }
}
