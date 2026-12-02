use std::net::SocketAddr;

use laravel::axum::{
    Extension,
    body::Bytes,
    extract::{ConnectInfo, Path},
    http::HeaderMap,
    response::Response,
};
use laravel::routing::Routing;
use serde::Deserialize;

use crate::firewall_ingress::PhpIngress;

use super::read::{Candidate, handle, outside_scope, validation};

pub(super) fn register(routing: &mut Routing) {
    routing.api(|route| {
        route.patch("/v1/database-connections/{database_connection}", update);
    });
}

async fn update(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(slug): Path<String>,
    ingress: Option<Extension<PhpIngress>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    handle(
        peer,
        &slug,
        ingress,
        &headers,
        Candidate {
            kind: "database.update",
            driver: "redis",
            action: "valkey.config.read",
        },
        |connection| {
            let input: IndexPatch = serde_json::from_slice(&body).map_err(|_| {
                validation(
                    "body",
                    "Provide a JSON object with only the database field.",
                )
            })?;
            let Some(index) = input.database else {
                return Err(outside_scope());
            };
            if !valid_index(&index) {
                return Err(validation(
                    "database",
                    "The database index is outside the range configured on this server.",
                ));
            }
            if index.parse::<i64>().ok()
                == connection
                    .database
                    .as_deref()
                    .and_then(|current| current.parse::<i64>().ok())
            {
                return Err(outside_scope());
            }
            Ok(())
        },
    )
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IndexPatch {
    #[serde(deserialize_with = "nullable_index")]
    database: Option<String>,
}

fn nullable_index<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    Option::<String>::deserialize(deserializer)
}

fn valid_index(index: &str) -> bool {
    !index.is_empty() && index.len() <= 3 && index.bytes().all(|byte| byte.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permits_only_the_stock_string_shape_for_a_database_index() {
        assert!(valid_index("0"));
        assert!(valid_index("999")); // The live server supplies the upper bound.
        for value in ["-1", "", "1.5", "1\n", "１", "1000"] {
            assert!(!valid_index(value));
        }
        for body in [
            r#"{}"#,
            r#"{"database":1}"#,
            r#"{"database":"1","database":"2"}"#,
            r#"{"database":"1","host":"other"}"#,
        ] {
            assert!(serde_json::from_str::<IndexPatch>(body).is_err());
        }
        assert!(
            serde_json::from_str::<IndexPatch>(r#"{"database":null}"#)
                .unwrap()
                .database
                .is_none()
        );
    }
}
