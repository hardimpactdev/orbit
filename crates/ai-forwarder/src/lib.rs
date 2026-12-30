//! Bridge-side model, annotation and device forwarding, the node's compiler cache, and a node's own access to the AI
//! router.

mod access;
mod credential;
mod devices;
mod files;
mod http;
mod sccache;
mod uplink;
mod watch;

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, Mac as _};
use hyper::{
    HeaderMap, Method, Uri,
    header::{AUTHORIZATION, HeaderValue, InvalidHeaderValue},
};
use sha2::Sha256;

pub use access::{
    Access, AccessChange, AccessState, AccessUpdate, AccessVersion, HeldCredential, OpenKey,
    Router, RouterKey, SealedRouter, Upstream, Upstreams,
};
pub use credential::{
    CredentialClient, CredentialDecision, CredentialRequest, CredentialVerifier,
    InstanceCredential, Pending, credential_subject,
};
pub use files::{
    CODEX_CONFIG, CODEX_USER_CONFIG, CODEX_USER_DIR, CONN_ANTIGRAVITY_API_KEY_SECRET,
    CONN_ANTIGRAVITY_API_KEY_SECRET_FILE, CONN_SETTINGS_REDACTION_MARKER, CREDENTIAL_MAX_LEN,
    ConnSettingsUpdate, LEGACY_MODEL_ENV, MODEL_ENV, annotation_files, codex_config,
    conn_antigravity_secret_path, conn_antigravity_uses_managed_key, conn_secrets_dir,
    conn_settings_path, conn_userdata_dir, is_instance_container, is_orbit_placeholder,
    is_placeholder_for, model_files, reconcile_conn_settings, without_obsolete_codex_provider,
};
pub use http::{
    BridgeState, Forwarder, PeerIdentity, PeerLookup, SccacheLookup, container_environment,
};
pub use sccache::{SccacheBucket, SccacheCache, SccachePeer};
pub use uplink::{ANSWER, Changes, Dial, Notice, Unanswered, Uplink, bus_connection, bus_reach};
pub use watch::{
    Connection, PermissionRefresh, connection_options, follow_access, follow_access_over,
    track_connection,
};

/// Fixed port on the private Instance bridge gateway.
pub const PORT: u16 = 8319;
/// Authentication header set only by the node forwarder.
pub const NODE_PROOF: &str = "x-orbit-model-forwarder";

/// The Core NATS subject that reports whether model forwarding is active.
pub fn activation_subject(prefix: &str, node: &str) -> String {
    format!("{prefix}.agent.{node}.model_forwarding")
}

/// The Hub notification that agents should re-read model forwarding activation.
pub fn activation_changed(prefix: &str) -> String {
    format!("{prefix}.model_forwarding.changed")
}

/// The Core NATS subject on which a node asks for its complete [`AccessState`].
pub fn access_subject(prefix: &str, node: &str) -> String {
    format!("{prefix}.agent.{node}.model_access")
}

/// The Core NATS subject of the Hub's [`AccessUpdate`]s for one node.
pub fn access_updates(prefix: &str, node: &str) -> String {
    format!("{prefix}.agent.{node}.model_access_updates")
}

/// The Hub's notification that every node should ask for a new [`AccessState`]: the Hub started, or the AI router
/// changed.
pub fn access_changed(prefix: &str) -> String {
    format!("{prefix}.model_access.changed")
}

fn signature(seed: &str, container: &str) -> Hmac<Sha256> {
    let mut mac =
        Hmac::<Sha256>::new_from_slice(seed.as_bytes()).expect("HMAC accepts keys of any length");
    mac.update(b"orbit.ai_router.container.v1:");
    mac.update(container.as_bytes());
    mac
}

/// A dev-scoped placeholder that carries the identity used to look up model rules.
pub fn placeholder(seed: &str, container: &str) -> String {
    let tag = URL_SAFE_NO_PAD.encode(signature(seed, container).finalize().into_bytes());
    format!("{container}.{tag}")
}

fn proof_message(prefix: &str, node: &str) -> String {
    format!("orbit.ai_router.forwarder.v1:{prefix}:{node}")
}

/// Signs a proof of the forwarding node's identity with its NATS user key.
///
/// # Errors
///
/// Returns an error if the key cannot sign.
pub fn node_proof(
    key: &nkeys::KeyPair,
    prefix: &str,
    node: &str,
) -> Result<String, nkeys::error::Error> {
    key.sign(proof_message(prefix, node).as_bytes())
        .map(|signature| URL_SAFE_NO_PAD.encode(signature))
}

/// Verifies the forwarding proof against the registered public key of the `WireGuard` peer.
pub fn verify_node_proof(public: &str, prefix: &str, node: &str, proof: &str) -> bool {
    let Ok(key) = nkeys::KeyPair::from_public_key(public) else {
        return false;
    };
    let Ok(signature) = URL_SAFE_NO_PAD.decode(proof) else {
        return false;
    };
    key.verify(proof_message(prefix, node).as_bytes(), &signature)
        .is_ok()
}

/// Only Hub annotation operations available to an Instance. Hub validates their queries.
fn annotation_route(method: &Method, uri: &Uri) -> bool {
    const ROOT: &str = "/api/v1/annotations";
    if uri.path() == ROOT {
        return matches!(*method, Method::GET | Method::POST);
    }
    let Some(rest) = uri
        .path()
        .strip_prefix(ROOT)
        .and_then(|path| path.strip_prefix('/'))
    else {
        return false;
    };
    let mut segments = rest.splitn(2, '/');
    let id = segments.next().unwrap_or_default();
    if !id.bytes().all(|b| b.is_ascii_digit()) || !id.parse::<i64>().is_ok_and(|n| n > 0) {
        return false;
    }
    matches!(
        (method, segments.next()),
        (&Method::PATCH | &Method::DELETE, None)
            | (
                &Method::POST,
                Some("claim" | "complete" | "release" | "reassign")
            )
            | (&Method::GET | &Method::PUT, Some("screenshot"))
    )
}

/// The model request forms a node accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Route {
    /// OpenAI-style model discovery.
    Models,
    /// Inference and token counting with the model in the JSON body.
    JsonModel,
    /// Gemini inference and token counting with the model in the path.
    Gemini,
}

/// Codex asks for its catalogue with one `client_version=<major>.<minor>.<patch>` query.
fn codex_catalogue_query(query: &str) -> bool {
    query
        .strip_prefix("client_version=")
        .is_some_and(|version| {
            let parts: Vec<&str> = version.split('.').collect();
            parts.len() == 3
                && parts.iter().all(|part| {
                    (1..=8).contains(&part.len()) && part.bytes().all(|b| b.is_ascii_digit())
                })
        })
}

/// Admits exact model API paths and queries, including Claude Code's fixed beta query and Codex's catalogue query.
fn route(method: &Method, uri: &Uri) -> Option<Route> {
    match (method, uri.path(), uri.query()) {
        (&Method::GET, "/v1/models", None) => Some(Route::Models),
        (&Method::GET, "/v1/models", Some(query)) if codex_catalogue_query(query) => {
            Some(Route::Models)
        }
        (&Method::POST, "/v1/messages" | "/v1/messages/count_tokens", None | Some("beta=true"))
        | (
            &Method::POST,
            "/v1/responses" | "/v1/responses/compact" | "/v1/chat/completions" | "/v1/embeddings",
            None,
        ) => Some(Route::JsonModel),
        (&Method::POST, path, query) => {
            let (model, operation) = path.strip_prefix("/v1beta/models/")?.split_once(':')?;
            if !matches!(
                (operation, query),
                ("streamGenerateContent", Some("alt=sse"))
                    | ("generateContent" | "countTokens", None)
            ) || model.is_empty()
                || !model
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
            {
                return None;
            }
            Some(Route::Gemini)
        }
        _ => None,
    }
}

/// Puts the client key `key` of the AI router into `headers`, where the API behind `route` at `uri` reads it. Fails if the
/// key does not fit a header.
fn authorize(
    headers: &mut HeaderMap,
    route: Route,
    uri: &Uri,
    key: &str,
) -> Result<(), InvalidHeaderValue> {
    let own = match route {
        Route::Gemini => Some("x-goog-api-key"),
        Route::JsonModel if uri.path().starts_with("/v1/messages") => Some("x-api-key"),
        Route::Models | Route::JsonModel => None,
    };
    let mut bearer = HeaderValue::from_str(&format!("Bearer {key}"))?;
    bearer.set_sensitive(true);
    headers.insert(AUTHORIZATION, bearer);
    if let Some(name) = own {
        let mut value = HeaderValue::from_str(key)?;
        value.set_sensitive(true);
        headers.insert(name, value);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use hyper::{Method, Uri};

    use super::{Route, route};

    fn models(uri: &'static str) -> bool {
        route(&Method::GET, &Uri::from_static(uri)) == Some(Route::Models)
    }

    #[test]
    fn model_discovery_admits_codex_catalogue_query() {
        assert!(models("/v1/models"));
        assert!(models("/v1/models?client_version=0.177.1"));
    }

    #[test]
    fn model_discovery_refuses_other_queries() {
        for uri in [
            "/v1/models?",
            "/v1/models?client_version=",
            "/v1/models?client_version=0.177",
            "/v1/models?client_version=0.177.1.2",
            "/v1/models?client_version=0.177.1-alpha",
            "/v1/models?client_version=0.177.1&client_version=0.177.1",
            "/v1/models?client_version=0..1",
            "/v1/models?limit=5",
            "/v1/models?client_version=0.177.1&x=1",
        ] {
            assert!(!models(uri), "{uri}");
        }
        let post = Uri::from_static("/v1/models?client_version=0.177.1");
        assert_eq!(route(&Method::POST, &post), None);
    }
}
