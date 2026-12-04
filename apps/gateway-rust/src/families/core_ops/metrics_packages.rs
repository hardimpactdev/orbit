//! Compare the deployment's pinned package coordinates with signed Node reads.
use std::collections::BTreeMap;
use std::time::Duration;

use laravel::axum::{Json, http::StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};

const PACKAGES: [&str; 3] = ["docker.io", "openssl", "prometheus-node-exporter"];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Request {
    node: i64,
}

fn pins(raw: &str) -> Option<BTreeMap<&'static str, String>> {
    let source: Value = serde_json::from_str(raw).ok()?;
    PACKAGES
        .into_iter()
        .map(|package| {
            source[package]
                .as_str()
                .filter(|value| !value.is_empty())
                .map(|value| (package, value.to_owned()))
        })
        .collect()
}

async fn coordinate(node: i64, package: &str, expected: &str) -> Option<()> {
    let line = crate::engine::request_read(
        node,
        node,
        &format!("metrics-package-{}", uuid::Uuid::new_v4()),
        "package.read",
        json!({"package":package}),
    )
    .await
    .ok()??;
    if line["status"] != "output" {
        return None;
    }
    let output: Value = serde_json::from_str(line["stdout"].as_str()?).ok()?;
    (output["coordinate"].as_str()? == expected).then_some(())
}

async fn coordinates(node: i64, versions: &BTreeMap<&str, String>) -> Option<()> {
    let [docker, openssl, exporter] = PACKAGES;
    let (a, b, c) = tokio::join!(
        coordinate(node, docker, versions.get(docker)?),
        coordinate(node, openssl, versions.get(openssl)?),
        coordinate(node, exporter, versions.get(exporter)?),
    );
    a.and(b).and(c)
}

pub(crate) async fn versions(node: i64) -> Option<BTreeMap<&'static str, String>> {
    let versions = std::env::var("ORBIT_RUST_METRICS_PACKAGE_VERSIONS")
        .ok()
        .and_then(|raw| pins(&raw))
        .filter(|_| node > 0)?;
    tokio::time::timeout(Duration::from_secs(4), coordinates(node, &versions))
        .await
        .ok()
        .flatten()?;
    Some(versions)
}

pub(crate) async fn qualify(
    Json(request): Json<Request>,
) -> Result<Json<BTreeMap<&'static str, String>>, StatusCode> {
    versions(request.node)
        .await
        .map(Json)
        .ok_or(StatusCode::UNPROCESSABLE_ENTITY)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_pins_require_all_three_exact_string_coordinates() {
        let input =
            r#"{"docker.io":"1:2","openssl":"3","prometheus-node-exporter":"4","other":"5"}"#;
        let versions = pins(input).unwrap();
        assert_eq!(versions.len(), 3);
        assert_eq!(versions["docker.io"], "1:2");
        assert!(pins(&input.replace("\"4\"", "4")).is_none());
        assert!(pins(&input.replace("\"3\"", "\"\"")).is_none());
    }
}
