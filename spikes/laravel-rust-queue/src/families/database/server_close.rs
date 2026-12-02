use std::net::SocketAddr;

use laravel::{
    axum::{
        Extension,
        body::Bytes,
        extract::{ConnectInfo, Path},
        http::{HeaderMap, StatusCode},
        response::Response,
    },
    routing::Routing,
};
use serde::Deserialize;

use super::server_create::{
    authorize, blocked, invalid, missing, outside_scope, parse, reject, replay, server,
};
use crate::{
    activity_http::{self, Answer, gateway_db},
    firewall_ingress::PhpIngress,
};

const KIND: &str = "database_server.close";

pub(super) fn register(routing: &mut Routing) {
    routing.api(|route| {
        route.patch("/v1/database-servers/{slug}", admit);
    });
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    #[serde(default)]
    require_password: serde_json::Value,
}

fn validate(raw: &[u8]) -> Result<(), Answer> {
    if parse::<Input>(raw)?.require_password != true {
        return Err(invalid(
            "require_password",
            "The require password field must be true.",
        ));
    }
    Ok(())
}

async fn admit(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(slug): Path<String>,
    Extension(ingress): Extension<PhpIngress>,
    headers: HeaderMap,
    raw: Bytes,
) -> Response {
    let request = activity_http::request_id(&headers);
    activity_http::gateway_response(
        KIND,
        &request,
        async {
            if let Some(denied) = authorize(peer).await? {
                return Ok(denied);
            }
            let mut tx = gateway_db()?.begin().await?;
            if let Some(answer) = replay(&mut tx, KIND, &headers, &ingress, &request).await? {
                return Ok(answer);
            }
            if let Err(answer) = validate(&raw) {
                return Ok(answer);
            }
            let Some(server) = server(&mut tx, &slug).await? else {
                return Ok(missing());
            };
            if server.driver != "redis" {
                return Ok(reject(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "database.driver_unsupported",
                    "Only a redis server can close its default user.",
                ));
            }
            if server.status != "active" {
                return Ok(reject(
                    StatusCode::CONFLICT,
                    "database.server_inactive",
                    "The Database server is not active.",
                ));
            }
            // A missing stored password is decisive. Confirming a populated ciphertext is
            // deferred to the supported ACL execution path, where the credential is needed.
            if tx
                .query(
                    "select id from database_connections where database_server_id=?
            and (password is null or trim(password)='') limit 1",
                )
                .bind(server.id)
                .scalar::<i64>()
                .await?
                .is_some()
            {
                return Ok(reject(
                    StatusCode::CONFLICT,
                    "database.server_in_use",
                    "A connection still has no password. Move its clients first.",
                ));
            }
            if server.default_open != Some(true) || server.process_id.is_none() {
                return Ok(outside_scope());
            }
            tx.commit().await?;
            Ok(blocked(
                server.node_id,
                &[
                    "docker.container.read",
                    "valkey.acl_user.ensure",
                    "valkey.endpoint.read",
                ],
                "sealed Valkey ACL mutation and fresh endpoint proof bound to the exact run",
            )
            .await)
        }
        .await,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_strict_true_patch_closes_default_access() {
        assert!(validate(br#"{"require_password":true}"#).is_ok());
        for body in [
            "{}",
            "[]",
            r#"{"require_password":1}"#,
            r#"{"require_password":"true"}"#,
            r#"{"require_password":true,"require_password":true}"#,
        ] {
            assert!(validate(body.as_bytes()).is_err());
        }
    }
}
