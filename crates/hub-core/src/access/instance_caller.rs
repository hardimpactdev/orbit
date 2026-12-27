//! Instance callers: annotation and device calls a host node vouches for one of its Instances.
//!
//! The host's services door forwards a guest's call as the host node, with the node's forwarding proof
//! ([`orbit_ai_forwarder::NODE_PROOF`]) and `X-Orbit-Instance: <id>`. Such a call is an Instance caller, admitted only
//! when all hold, else `403 instance_caller.refused`:
//!
//! - exactly one well-formed header: a positive decimal without sign or leading zero;
//! - the WireGuard caller node signed the forwarding proof, the same check the model relay makes ([`forwarder`]);
//! - the Instance exists and runs on that node;
//! - the route is an annotation route or a task preview read ([`ROUTES`]), or a device route ([`DEVICE_ROUTES`]) from a Linux host.
//!
//! The header only narrows. The call still acts as its node ([`super::Caller`]) under every access check that node
//! meets, and the handlers narrow it further to the Instance ([`InstanceCaller`]). A header the Hub cannot vouch
//! for is refused, never ignored: a container that reaches the Hub as its host node cannot name an Instance.

use axum::http::{HeaderMap, StatusCode};

use crate::api::{ApiError, ApiResult};
use crate::db::{
    self,
    instances::{power, status},
};

/// The header that names the Instance a call is vouched for.
pub const HEADER: &str = "x-orbit-instance";

/// The annotation operations an Instance caller may reach, and the UI evidence of the task it belongs to.
pub const ROUTES: &[&str] = &[
    "annotation:create",
    "annotation:list",
    "annotation:claim",
    "annotation:complete",
    "annotation:release",
    "annotation:update",
    "annotation:reassign",
    "annotation:delete",
    "annotation:screenshot:upload",
    "annotation:screenshot:download",
    "task:preview",
    "task:preview:image",
];

/// The device operations an Instance caller on a Linux host may reach: discovery, and the token its host spends on the
/// Mac for one operation. A macOS host vouches for no device call: its VMs use no other Mac's devices.
pub const DEVICE_ROUTES: &[&str] = &["devices:node-list", "devices:node-token"];

/// The Instance a call is narrowed to, set beside [`super::Caller`] for an admitted Instance caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstanceCaller {
    pub instance_id: i64,
    /// The Instance's Project: the destination of everything it files.
    pub project_id: i64,
    /// The Instance's own Conn environment, once its server reported one. Every environment the caller names must be
    /// this one.
    pub environment_id: Option<String>,
}

impl InstanceCaller {
    /// Whether `environment` is the Instance's own Conn environment.
    #[must_use]
    pub fn owns_environment(&self, environment: &str) -> bool {
        self.environment_id.as_deref() == Some(environment)
    }

    /// The idempotency scope of the Instance under its node's scope, so two Instances on one node never share a key.
    #[must_use]
    pub fn idempotency_scope(&self, node_scope: &str) -> String {
        format!("{node_scope} instance {}", self.instance_id)
    }
}

/// The refusal for every Instance call the Hub does not vouch for. It never says which check failed.
#[must_use]
pub fn refused() -> ApiError {
    ApiError::new(
        StatusCode::FORBIDDEN,
        "instance_caller.refused",
        "The Instance call is not vouched for by its node.",
    )
}

/// The Instance the request names: `Ok(None)` without the header, `Err(())` for a repeated or malformed one.
#[expect(clippy::result_unit_err, reason = "every failure is the same refusal")]
pub fn requested(headers: &HeaderMap) -> Result<Option<i64>, ()> {
    let mut values = headers.get_all(HEADER).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(());
    }
    let text = value.to_str().map_err(|_| ())?;
    if text.is_empty() || text.starts_with('0') || !text.bytes().all(|b| b.is_ascii_digit()) {
        return Err(());
    }
    text.parse::<i64>().map(Some).map_err(|_| ())
}

/// Whether node `name`'s registered key signed the forwarding `proof`, and the node may forward: a Linux node with the
/// active `app-dev` role, or a macOS task runner, which cannot hold the Linux-only role, so its platform admits it.
/// The model relay and Instance callers share this check.
pub async fn forwarder(prefix: &str, name: &str, proof: &str) -> db::Result<bool> {
    let Some(node) = db::get_node(name).await? else {
        return Ok(false);
    };
    let Some(key) = node.nats_key.as_deref() else {
        return Ok(false);
    };
    if !orbit_ai_forwarder::verify_node_proof(key, prefix, name, proof) {
        return Ok(false);
    }
    Ok(node.platform == "macos" || db::access::has_active_role(name, "app-dev").await?)
}

/// Vouches for the Instance call a request makes, if it names one. `node` is the WireGuard caller node, `operation` the
/// matched route's operation. `Ok(None)` when the request sends no header: it is no Instance caller and stays as it is.
pub async fn vouch(
    prefix: &str,
    node: Option<&str>,
    operation: Option<&str>,
    headers: &HeaderMap,
) -> ApiResult<Option<InstanceCaller>> {
    let instance_id = match requested(headers) {
        Ok(None) => return Ok(None),
        Ok(Some(id)) => id,
        Err(()) => return Err(refused()),
    };
    let Some(node) = node else {
        return Err(refused());
    };
    let devices = operation.is_some_and(|op| DEVICE_ROUTES.contains(&op));
    if !devices && !operation.is_some_and(|op| ROUTES.contains(&op)) {
        return Err(refused());
    }
    let proof = match headers
        .get_all(orbit_ai_forwarder::NODE_PROOF)
        .iter()
        .collect::<Vec<_>>()
        .as_slice()
    {
        [proof] => proof.to_str().map_err(|_| refused())?,
        _ => return Err(refused()),
    };
    if !forwarder(prefix, node, proof).await? {
        return Err(refused());
    }
    // Only a Linux node holds the role, so it tells the two kinds of forwarder apart.
    if devices && !db::access::has_active_role(node, "app-dev").await? {
        return Err(refused());
    }
    let Some(instance) = db::instances::get(instance_id).await? else {
        return Err(refused());
    };
    if instance.node != node || instance.status != status::ACTIVE || instance.power != power::AWAKE
    {
        return Err(refused());
    }
    let environment_id = db::conn::get(instance_id)
        .await?
        .and_then(|env| env.environment_id);
    Ok(Some(InstanceCaller {
        instance_id,
        project_id: instance.project_id,
        environment_id,
    }))
}

#[cfg(test)]
mod tests {
    use axum::http::{HeaderMap, HeaderValue};

    use super::{HEADER, requested};

    fn headers(values: &[&str]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for value in values {
            headers.append(HEADER, HeaderValue::from_str(value).unwrap());
        }
        headers
    }

    #[test]
    fn the_header_is_one_positive_decimal() {
        assert_eq!(requested(&headers(&[])), Ok(None));
        assert_eq!(requested(&headers(&["42"])), Ok(Some(42)));
        for bad in [
            "0",
            "042",
            "-1",
            "+1",
            "1.0",
            "x",
            "",
            " 1",
            "99999999999999999999",
        ] {
            assert_eq!(requested(&headers(&[bad])), Err(()), "{bad:?}");
        }
        assert_eq!(requested(&headers(&["1", "1"])), Err(()));
    }
}
