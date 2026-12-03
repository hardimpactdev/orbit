use std::net::SocketAddr;

use super::{engine as worker, read};
use laravel::axum::{
    Extension,
    body::Bytes,
    extract::{ConnectInfo, Path},
    http::HeaderMap,
    response::Response,
};
use laravel::db::AnyTransaction;
use laravel::routing::Routing;
use orbit_executor_core::action::Action;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::firewall_ingress::PhpIngress;

use super::read::{Candidate, handle, outside_scope, validation};

pub(super) fn register(routing: &mut Routing) {
    routing.api(|route| {
        route.patch(
            "/v1/database-connections/{database_connection}",
            super::public_update::dispatch,
        );
    });
}

pub(super) async fn admit(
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
            definition: &ENGINE,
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
            Ok(json!({"index":index.parse::<u32>().expect("validated index")}))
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
#[expect(
    clippy::items_after_test_module,
    reason = "Keep the migration module layout until the formatting follow-up"
)]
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

pub(super) static ENGINE: worker::Definition = worker::Definition {
    kind: "database.update",
    fence: read::fence,
    steps: &[
        read::INSPECT,
        worker::StepDefinition {
            name: "check-index",
            action: Action::ValkeyConfigRead,
            budget_ms: 60_000,
            resend_ms: 35_000,
            order_input: |intent, previous| {
                Ok(json!({"run":read::run(intent, previous, 6379)?,"key":"databases"}))
            },
            evidence: |intent, previous, outcome| {
                let output = read::output(outcome)?;
                read::same_run(previous, &output)?;
                let count = output["databases"].as_u64().filter(|count| *count > 0)?;
                Some(json!({"index_valid":intent["index"].as_u64()? < count}))
            },
            failure_code: |_| "database.server_command_failed",
        },
    ],
    project: |tx, intent, _| Box::pin(project(tx, intent)),
    project_failure: Some(|_, _, _, _, _| Box::pin(async { Ok("Check the index fits") })),
};

async fn project(tx: &mut AnyTransaction<'_>, intent: &Value) -> laravel::Result<Value> {
    let index = intent["index"].as_u64().ok_or_else(read::intent_invalid)?;
    let connection = intent["connection_id"]
        .as_i64()
        .ok_or_else(read::intent_invalid)?;
    let result = tx
        .query(
            "update database_connections set \"database\"=?,updated_at=?
        where id=? and database_server_id=? and \"database\"=?",
        )
        .bind(index.to_string())
        .bind(crate::engine::now())
        .bind(connection)
        .bind(
            intent["server_id"]
                .as_i64()
                .ok_or_else(read::intent_invalid)?,
        )
        .bind(
            intent["database"]
                .as_str()
                .ok_or_else(read::intent_invalid)?,
        )
        .statement()
        .await?;
    if result.rows_affected() != 1 {
        return Err(read::intent_invalid());
    }
    super::notices::connection(tx, "database.updated", connection).await?;
    Ok(json!({"backend":"active"}))
}
