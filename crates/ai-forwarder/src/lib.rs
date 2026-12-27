//! Bridge-side model, annotation and device forwarding and the Hub's typed guard protocol.

mod devices;
mod files;
mod http;
#[cfg(feature = "guard-store")]
mod store;
mod task_guard;
mod watch;

use std::collections::{BTreeMap, BTreeSet};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, Mac as _};
use hyper::{Method, Uri};
use serde::{Deserialize, Serialize};
use sha2::Sha256;

pub use files::{
    CODEX_CONFIG, CODEX_USER_CONFIG, CODEX_USER_DIR, CONN_ANTIGRAVITY_API_KEY_SECRET,
    CONN_ANTIGRAVITY_API_KEY_SECRET_FILE, CONN_SETTINGS_REDACTION_MARKER, CREDENTIAL_MAX_LEN,
    ConnSettingsUpdate, LEGACY_MODEL_ENV, MODEL_ENV, annotation_files, codex_config,
    conn_antigravity_secret_path, conn_antigravity_uses_managed_key, conn_secrets_dir,
    conn_settings_path, conn_userdata_dir, is_instance_container, is_orbit_placeholder,
    is_placeholder_for, model_files, reconcile_conn_settings, without_obsolete_codex_provider,
};
pub use http::{
    BridgeState, Forwarder, PeerIdentity, PeerLookup, container_environment, request_headers,
    response_headers,
};
#[cfg(feature = "guard-store")]
pub use store::GuardStore;
pub use task_guard::{
    CredentialClient, CredentialDecision, CredentialRequest, CredentialVerifier,
    InstanceCredential, Pending, TaskGuard, TaskGuardClient, TaskGuardDecision, TaskGuardRequest,
    TaskGuards, credential_subject, task_guard_subject,
};
pub use watch::{Connection, PermissionRefresh, connection_options, follow, track_connection};

/// Fixed port on the private Instance bridge gateway.
pub const PORT: u16 = 8319;
/// Prefix of the internal Hub HTTP route that injects the `CLIProxyAPI` credential.
pub const RELAY_PATH: &str = "/__orbit/ai-router";
/// Authentication header set only by the node forwarder.
pub const NODE_PROOF: &str = "x-orbit-model-forwarder";

/// The Hub-owned guards bucket.
pub fn bucket(prefix: &str) -> String {
    format!("{prefix}_ai_router_guards")
}

/// The live KV subject for a node or wildcard.
pub fn guard_subject(prefix: &str, node: &str) -> String {
    format!("$KV.{}.{node}", bucket(prefix))
}

/// The Core NATS subject for a node's initial guard snapshot.
pub fn snapshot_subject(prefix: &str, node: &str) -> String {
    format!("{prefix}.agent.{node}.ai_router_guards")
}

/// The Core NATS subject that reports whether model forwarding is active.
pub fn activation_subject(prefix: &str, node: &str) -> String {
    format!("{prefix}.agent.{node}.model_forwarding")
}

/// The Hub notification that agents should re-read model forwarding activation.
pub fn activation_changed(prefix: &str) -> String {
    format!("{prefix}.model_forwarding.changed")
}

/// A full replacement of the policies for one node, with a monotonically increasing revision.
/// Keys are container identities. An absent policy allows all models, and an empty set denies all.
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Guards {
    /// Revision assigned by the Hub when it stores the replacement.
    pub revision: u64,
    /// Exact model IDs each restricted development Instance or task container can use.
    pub models: BTreeMap<String, BTreeSet<String>>,
    /// Containers the Hub tagged as guarded: each must pass its task guard, and never sees an unfiltered model list.
    /// An untagged container without a policy is an unrestricted development or feature Instance and keeps every
    /// model. A replacement carries the whole set, so a removed tag leaves with the next revision.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub guarded: BTreeSet<String>,
}

impl Guards {
    fn allows(&self, container: &str, model: &str) -> bool {
        self.models
            .get(container)
            .is_none_or(|allowed| allowed.contains(model))
    }

    fn tagged(&self, container: &str) -> bool {
        self.guarded.contains(container)
    }
}

/// Bootstrap reply. The relay origin and policy contain no upstream credential.
#[derive(Debug, Serialize, Deserialize)]
pub struct Snapshot {
    /// The Hub serves Instance credential requests for this node.
    #[serde(default)]
    pub hub_credentials: bool,
    /// The Hub's private HTTP origin. None until the Hub has a serving address.
    pub origin: Option<std::net::SocketAddr>,
    /// Current policy for the requesting node.
    pub guards: Guards,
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

fn authenticate<'a>(seed: &str, token: &'a str) -> Option<&'a str> {
    let (container, tag) = token.rsplit_once('.')?;
    if container.is_empty()
        || !container
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-')
    {
        return None;
    }
    let tag = URL_SAFE_NO_PAD.decode(tag).ok()?;
    signature(seed, container).verify_slice(&tag).ok()?;
    Some(container)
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

/// The UI evidence of the Instance's own task, read only and without a query. The Hub checks whose task it is.
fn preview_route(method: &Method, uri: &Uri) -> bool {
    let number = |text: &str| {
        (1..=18).contains(&text.len())
            && !text.starts_with('0')
            && text.bytes().all(|b| b.is_ascii_digit())
    };
    let commit = |text: &str| {
        matches!(text.len(), 40 | 64)
            && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    };
    let Some(rest) = uri.path().strip_prefix("/api/v1/tasks/") else {
        return false;
    };
    *method == Method::GET
        && uri.query().is_none()
        && match rest.split('/').collect::<Vec<_>>()[..] {
            [task, "previews", sha, evidence] => number(task) && commit(sha) && number(evidence),
            [task, "previews", sha, evidence, "images", image] => {
                number(task) && commit(sha) && number(evidence) && number(image)
            }
            _ => false,
        }
}

/// The model request forms accepted by both the node and the relay.
#[derive(Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Route<'a> {
    /// OpenAI-style model discovery.
    Models,
    /// Inference and token counting with the model in the JSON body.
    JsonModel,
    /// Gemini inference and token counting with the model in the path.
    Gemini(&'a str),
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
pub fn route<'a>(method: &Method, uri: &'a Uri) -> Option<Route<'a>> {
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
            Some(Route::Gemini(model))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use hyper::{Method, Uri};

    use super::{Route, preview_route, route};

    fn models(uri: &'static str) -> bool {
        route(&Method::GET, &Uri::from_static(uri)) == Some(Route::Models)
    }

    #[test]
    fn only_preview_reads_of_one_revision_pass_the_door() {
        let sha = "0123456789abcdef0123456789abcdef01234567";
        let allowed = |method: &Method, path: &str| {
            preview_route(method, &path.replace("SHA", sha).parse().unwrap())
        };
        for path in [
            "/api/v1/tasks/7/previews/SHA/3",
            "/api/v1/tasks/7/previews/SHA/3/images/2",
        ] {
            assert!(allowed(&Method::GET, path), "{path}");
            for method in [Method::POST, Method::PUT, Method::DELETE, Method::HEAD] {
                assert!(!allowed(&method, path), "{method} {path}");
            }
        }
        for path in [
            "/api/v1/tasks/7",
            "/api/v1/tasks/7/history",
            "/api/v1/tasks/7/previews",
            "/api/v1/tasks/7/previews/main",
            "/api/v1/tasks/7/previews/SHA/3/",
            "/api/v1/tasks/7/previews/SHA/3?x=1",
            "/api/v1/tasks/07/previews/SHA/3",
            "/api/v1/tasks/7/previews/SHA/3/images/0",
            "/api/v1/tasks/7/previews/SHA/3/images/../1",
            "/api/v1/tasks/7/previews/SHA",
            "/api/v1/tasks/7/previews/SHA/0",
        ] {
            assert!(!allowed(&Method::GET, path), "{path}");
        }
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
