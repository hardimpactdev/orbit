//! Frozen agent and SSH identity for native publication participants.
use std::{collections::BTreeMap, path::Path};

use laravel::{axum::http::StatusCode, db::AnyTransaction};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::activity_http::{Answer, error};

#[derive(Deserialize)]
pub(crate) struct AgentDelivery {
    commit: String,
    version: String,
    artifacts: BTreeMap<String, Artifact>,
}

#[derive(Deserialize)]
struct Artifact {
    sha256: String,
}

impl AgentDelivery {
    pub(crate) async fn load(gateway_application: &Path) -> laravel::Result<Self> {
        let path = std::env::var_os("ORBIT_AGENT_DELIVERY")
            .unwrap_or_else(|| "../agent/delivery/manifest.json".into());
        let bytes = tokio::fs::read(gateway_application.join(path)).await?;
        Self::parse(&bytes)
    }

    fn parse(bytes: &[u8]) -> laravel::Result<Self> {
        let manifest: Self = serde_json::from_slice(bytes)?;
        if manifest.artifacts.iter().any(|(name, artifact)| {
            name.parse::<i64>()
                .is_ok_and(|number| number.to_string() == *name)
                || !valid_digest(&artifact.sha256)
        }) {
            return Err(crate::engine::fail(
                "The agent delivery manifest has an invalid artifact.",
            ));
        }
        Ok(manifest)
    }

    pub(crate) fn pin(&self, platform: &str, architecture: &str) -> laravel::Result<&str> {
        let architecture = match (platform, architecture) {
            (_, "amd64" | "x86_64") => "x86_64",
            ("macos", "arm64" | "aarch64") => "aarch64",
            (_, architecture) => architecture,
        };
        let key = format!("{platform}-{architecture}");
        self.artifacts
            .get(&key)
            .map(|artifact| artifact.sha256.as_str())
            .ok_or_else(|| {
                crate::engine::fail("The agent delivery has no build for the publication Node.")
            })
    }

    pub(crate) fn commit(&self) -> &str {
        &self.commit
    }

    pub(crate) fn version(&self) -> &str {
        &self.version
    }
}

fn valid_digest(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

#[derive(laravel::db::FromRow)]
struct Node {
    user: String,
    platform: Option<String>,
    architecture: Option<String>,
}

pub(crate) async fn router_identity(
    tx: &mut AnyTransaction<'_>,
    id: i64,
    delivery: &AgentDelivery,
) -> laravel::Result<Result<Value, Answer>> {
    let node = tx
        .query("select user, platform, architecture from nodes where id = ?")
        .bind(id)
        .select_one_as::<Node>()
        .await?;
    let Some(node) = node else {
        return Ok(Err(error(
            StatusCode::NOT_FOUND,
            "http.404",
            "Resource not found.",
            json!({}),
        )));
    };
    if node.platform.as_deref() != Some("linux") || !linux_user(&node.user) {
        return Ok(Err(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "cluster.router_node_invalid",
            "Router participants require a configured Linux Node account.",
            json!({}),
        )));
    }
    let pin = delivery.pin("linux", node.architecture.as_deref().unwrap_or_default())?;
    let transport = match crate::firewall_swamp::ssh_input(tx, id).await? {
        Ok(transport) => transport,
        Err(answer) => return Ok(Err(answer)),
    };
    let target = &transport["target"];
    Ok(Ok(json!({
        "node_id": id,
        "user": node.user,
        "agent_sha256": pin,
        "control_node_id": transport["control_node_id"],
        "host_keys": target["host_keys"],
        "connection": {
            "nodeHost": target["host"],
            "nodeUser": target["user"],
            "nodePort": target["port"],
            "nodeIdentityFile": transport["identity_file"],
            "become": true,
        }
    })))
}

fn linux_user(user: &str) -> bool {
    user.len() <= 32
        && user
            .as_bytes()
            .first()
            .is_some_and(|byte| matches!(byte, b'a'..=b'z' | b'_'))
        && user
            .bytes()
            .all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_frozen_pins_without_inventing_unsupported_agent_builds() -> laravel::Result<()> {
        let digest = "a".repeat(64);
        let fixture = json!({
            "commit":"source","version":"0.32.0",
            "artifacts":{"linux-x86_64":{"sha256":digest},"macos-aarch64":{"sha256":digest}},
        });
        let parsed = AgentDelivery::parse(fixture.to_string().as_bytes())?;
        assert_eq!(parsed.commit(), "source");
        assert_eq!(parsed.version(), "0.32.0");
        assert_eq!(parsed.pin("linux", "amd64")?, digest);
        assert_eq!(parsed.pin("macos", "arm64")?, digest);
        assert!(parsed.pin("linux", "arm64").is_err());
        Ok(())
    }
}
