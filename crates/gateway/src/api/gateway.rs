//! Gateway routes.

use std::sync::LazyLock;

use axum::{
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use chrono::Utc;
use laravel::container::Inject;
use serde_json::json;
use sha2::{Digest, Sha256};

use super::{ApiError, ApiResult, data};
use crate::{AppState, db};

const OPENAPI: &str = include_str!("../../../../docs/openapi.json");
static OPENAPI_SHA256: LazyLock<HeaderValue> = LazyLock::new(|| {
    HeaderValue::from_str(&format!("{:x}", Sha256::digest(OPENAPI.as_bytes())))
        .expect("a hex digest is a valid header value")
});

pub fn routes(route: &mut super::Api<'_>) {
    route.get("gateway:status", "/gateway/status", status);
    route.get("gateway:trust", "/ca/root", root_ca);
    route.get("gateway:openapi", "/openapi.json", openapi);
}

async fn status(state: Inject<AppState>) -> ApiResult {
    let now = Utc::now();
    let (database_ok, nodes) = {
        let names = db::node_names().await;
        let ok = db::ping().await.is_ok() && names.is_ok();
        let counts = names.ok().map(|rows| {
            let total = rows.len() as i64;
            let online = rows
                .into_iter()
                .filter(|name| state.presence.is_online(name))
                .count() as i64;
            (total, online)
        });
        (ok, counts)
    };
    let nats_connected = state.nats.connection_state() == async_nats::connection::State::Connected;
    Ok(data(json!({
        "version": crate::gateway_release::VERSION,
        "started_at": state.started_at,
        "uptime_secs": (now - state.started_at).num_seconds(),
        "nats_connected": nats_connected,
        "database_ok": database_ok,
        "nodes": nodes.map(|(total, online)| json!({"total": total, "online": online})),
    })))
}

async fn root_ca() -> ApiResult<Response> {
    let certificate = db::pki::root_certificate().await?.ok_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "gateway.ca_unavailable",
            "The Fleet Root CA is unavailable.",
        )
    })?;
    Ok((
        [(header::CONTENT_TYPE, "application/x-pem-file")],
        certificate,
    )
        .into_response())
}

async fn openapi() -> Response {
    (
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            ),
            (
                header::HeaderName::from_static("x-orbit-openapi-sha256"),
                OPENAPI_SHA256.clone(),
            ),
        ],
        OPENAPI,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeSet, net::Ipv4Addr};

    use laravel::Application;
    use serde_json::Value;

    use super::*;
    use crate::api::tests::{GatewayRequests, path_shape};

    const ROOT_PATH: &str = "/api/v1/ca/root";
    const OPENAPI_PATH: &str = "/api/v1/openapi.json";
    const PEER: Ipv4Addr = Ipv4Addr::new(10, 44, 0, 9);

    async fn record_peer() {
        db::access::insert_operator_node("reader", &PEER.to_string(), "macos", Utc::now())
            .await
            .unwrap();
    }

    #[laravel::test(app = crate::app::testing)]
    async fn root_ca_reads_one_stored_ca_certificate(app: Application) {
        record_peer().await;
        app.get(ROOT_PATH)
            .with_ip(PEER)
            .await
            .assert_status(StatusCode::SERVICE_UNAVAILABLE)
            .assert_json_path("error.code", "gateway.ca_unavailable");
        assert!(db::pki::root_certificate().await.unwrap().is_none());

        let stored = crate::pki::generate(false).await.unwrap();
        let response = app.get(ROOT_PATH).with_ip(PEER).await;
        response
            .assert_ok()
            .assert_header("content-type", "application/x-pem-file");
        let body = response.text();
        let blocks = pem::parse_many(&body).unwrap();
        let [certificate] = blocks.as_slice() else {
            panic!("expected exactly one PEM block");
        };
        assert_eq!(certificate.tag(), "CERTIFICATE");
        let (remaining, cert) =
            x509_parser::parse_x509_certificate(certificate.contents()).unwrap();
        assert!(remaining.is_empty());
        assert!(cert.basic_constraints().unwrap().unwrap().value.ca);
        assert!(!body.contains("PRIVATE KEY"));
        assert_eq!(body, stored.certificate);
        assert!(
            db::sql("SELECT id FROM operations")
                .unwrap()
                .select_one()
                .await
                .unwrap()
                .is_none()
        );
    }

    #[laravel::test(app = crate::app::testing)]
    async fn gateway_reads_require_a_peer_and_check_browser_origin(app: Application) {
        record_peer().await;
        for path in [ROOT_PATH, OPENAPI_PATH] {
            app.get(path)
                .with_ip(Ipv4Addr::LOCALHOST)
                .await
                .assert_forbidden()
                .assert_json_path("error.code", "peer.identity_unknown");
            app.get(path)
                .with_ip(PEER)
                .header("origin", "https://other.example")
                .await
                .assert_forbidden()
                .assert_json_path("error.code", "peer.origin_forbidden");
        }
    }

    #[test]
    fn openapi_documents_the_canonical_gateway_release_repository() {
        let repository = crate::github::release::DEFAULT_REPOSITORY;
        assert_eq!(repository, "hardimpactdev/orbit");
        let spec: Value = serde_json::from_str(OPENAPI).unwrap();
        let description = spec["paths"]["/api/v1/gateway/release-automation"]["get"]["description"]
            .as_str()
            .unwrap();
        assert!(description.contains(&format!("The source defaults to `{repository}`")));
    }

    /// The served document is the checked-in `docs/openapi.json`, byte for byte, so a build that embeds a stale copy
    /// fails here. Clients generate from that file (Conn's `conn-gateway-api` pins its sha256). With
    /// `ORBIT_OPENAPI_EXPORT=<file>`, the test writes the served body and its digest header there, for
    /// `contracts/check-gateway-api.sh` to compare with the clients' pins.
    #[laravel::test(app = crate::app::testing)]
    async fn served_openapi_is_the_checked_in_document(app: Application) {
        record_peer().await;
        let response = app.get(OPENAPI_PATH).with_ip(PEER).await;
        let served = response.text();
        let header = response
            .headers()
            .get("x-orbit-openapi-sha256")
            .and_then(|value| value.to_str().ok())
            .unwrap()
            .to_owned();
        let on_disk = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../docs/openapi.json"
        ))
        .unwrap();
        assert!(
            served.as_bytes() == on_disk.as_slice(),
            "the Gateway serves docs/openapi.json as checked in; rebuild after changing it"
        );
        assert_eq!(header, format!("{:x}", Sha256::digest(&on_disk)));
        if let Some(export) = std::env::var_os("ORBIT_OPENAPI_EXPORT") {
            std::fs::write(&export, served.as_bytes()).unwrap();
            let mut digest = export;
            digest.push(".sha256");
            std::fs::write(digest, format!("{header}\n")).unwrap();
        }
    }

    #[laravel::test(app = crate::app::testing)]
    async fn served_openapi_matches_the_digest_and_registered_routes(app: Application) {
        record_peer().await;
        let response = app.get(OPENAPI_PATH).with_ip(PEER).await;
        let body = response.text();
        let digest = format!("{:x}", Sha256::digest(body.as_bytes()));
        response
            .assert_ok()
            .assert_header("content-type", "application/json")
            .assert_header("x-orbit-openapi-sha256", &digest);
        assert_eq!(body, OPENAPI);

        let spec: Value = serde_json::from_str(&body).unwrap();
        let mut documented = BTreeSet::new();
        for (path, item) in spec["paths"].as_object().unwrap() {
            for method in [
                "delete", "get", "head", "options", "patch", "post", "put", "trace",
            ] {
                if let Some(operation) = item.get(method) {
                    assert!(operation.is_object(), "{method} {path}");
                    documented.insert((method.to_ascii_uppercase(), path_shape(path)));
                }
            }
        }
        // Routes of test-only extensions exist only in test builds, so the document must not describe them.
        let registered: BTreeSet<_> = crate::api::catalogue()
            .iter()
            .filter(|operation| !crate::extensions::is_test_only(operation))
            .map(|operation| (operation.method.to_string(), path_shape(&operation.path)))
            .collect();
        let missing: Vec<_> = registered.difference(&documented).collect();
        let extra: Vec<_> = documented.difference(&registered).collect();
        assert!(
            missing.is_empty(),
            "undocumented Gateway routes: {missing:?}"
        );
        assert!(
            extra.is_empty(),
            "OpenAPI operations without a route: {extra:?}"
        );
    }
}
