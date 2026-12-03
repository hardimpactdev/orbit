use std::{net::SocketAddr, sync::LazyLock};

use super::{engine as worker, read};
use laravel::axum::{
    Extension,
    body::Bytes,
    extract::{ConnectInfo, Path},
    http::HeaderMap,
    response::Response,
};
use laravel::routing::Routing;
use orbit_executor_core::action::Action;
use pcre2::bytes::Regex;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::firewall_ingress::PhpIngress;

use super::read::{Candidate, handle, outside_scope, validation};

pub(super) fn register(routing: &mut Routing) {
    routing.api(|route| {
        route.post(
            "/v1/database-connections/{database_connection}/query",
            write,
        );
    });
}

async fn write(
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
            kind: "database.write",
            driver: "pgsql",
            definition: &ENGINE,
        },
        |_| {
            let input: Query = serde_json::from_slice(&body).map_err(|_| {
                validation("body", "Provide a JSON object with sql and optional write.")
            })?;
            let sql = input
                .sql
                .trim_matches([' ', '\t', '\n', '\r', '\0', '\x0b']);
            if sql.is_empty() || sql.len() > 16384 {
                return Err(validation(
                    "sql",
                    "SQL statement is required and must be at most 16384 characters.",
                ));
            }
            if !write_flag(input.write.as_ref())? {
                return Err(outside_scope());
            }
            assignment(sql).ok_or_else(outside_scope)
        },
    )
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Query {
    sql: String,
    #[serde(default, deserialize_with = "present_value")]
    write: Option<Value>,
}

fn present_value<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

fn write_flag(flag: Option<&Value>) -> Result<bool, crate::activity_http::Answer> {
    match flag {
        Some(Value::Bool(true)) => Ok(true),
        None | Some(Value::Bool(false)) => Ok(false),
        Some(value) if value.as_i64() == Some(1) || value.as_str() == Some("1") => Ok(true),
        Some(value) if value.as_i64() == Some(0) || value.as_str() == Some("0") => Ok(false),
        _ => Err(validation(
            "write",
            "The write field must be true or false.",
        )),
    }
}

// This only selects the admitted SQL shape. Table kind, primary key, column
// types and automatic effects require catalog checks in the executor's transaction.
fn assignment(sql: &str) -> Option<Value> {
    static UPDATE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?i)\Aupdate[ \t\r\n]+([a-z_][a-z0-9_]{0,62})\.([a-z_][a-z0-9_]{0,62})",
            r"[ \t\r\n]+set[ \t\r\n]+([a-z_][a-z0-9_]{0,62})[ \t\r\n]*=[ \t\r\n]*([+-]?[0-9]+)",
            r"[ \t\r\n]+where[ \t\r\n]+([a-z_][a-z0-9_]{0,62})[ \t\r\n]*=[ \t\r\n]*([+-]?[0-9]+)",
            r"[ \t\r\n]*;?\z"
        ))
        .expect("fixed PostgreSQL UPDATE pattern")
    });
    let captures = UPDATE.captures(sql.as_bytes()).ok()??;
    let get = |index| captures.get(index).expect("fixed capture").as_bytes();
    if get(3).eq_ignore_ascii_case(get(5)) {
        return None;
    }
    let text = |index| std::str::from_utf8(get(index)).ok();
    let name = |index| text(index).map(str::to_ascii_lowercase);
    let integer = |index| text(index)?.parse::<i64>().ok();
    Some(
        json!({"schema":name(1)?,"table":name(2)?,"value_column":name(3)?,"key_column":name(5)?,
        "assignment":{"value":integer(4)?,"key":integer(6)?}}),
    )
}

#[cfg(test)]
#[expect(
    clippy::items_after_test_module,
    reason = "Keep the migration module layout until the formatting follow-up"
)]
mod tests {
    use super::*;

    #[test]
    fn selects_only_one_qualified_integer_assignment_to_a_distinct_column() {
        assert!(assignment("UpDaTe public.items SET qty = -7 WHERE ID = +1;").is_some());
        for sql in [
            "UPDATE items SET qty = 7 WHERE id = 1",
            "UPDATE public.items SET id = 7 WHERE ID = 1",
            "UPDATE public.items SET qty = 7 WHERE id = 1 OR id = 2",
            "UPDATE public.items SET qty = 7 WHERE id = 1; SELECT 1",
            "UPDATE public.items SET qty = 7.0 WHERE id = 1",
            "UPDATE public.items SET qty = 9223372036854775808 WHERE id = 1",
            "UPDATE public.items SET qty = 7 WHERE id = 1 RETURNING id",
            "SELECT 1",
        ] {
            assert!(assignment(sql).is_none(), "{sql}");
        }
    }

    #[test]
    fn checks_stock_boolean_forms_and_rejects_duplicate_fields() {
        assert!(write_flag(Some(&Value::String("1".into()))).unwrap());
        assert!(!write_flag(None).unwrap());
        let null: Query = serde_json::from_str(r#"{"sql":"x","write":null}"#).unwrap();
        assert!(write_flag(null.write.as_ref()).is_err());
        assert!(serde_json::from_str::<Query>(r#"{"sql":"x","sql":"y"}"#).is_err());
    }
}

pub(super) static ENGINE: worker::Definition = worker::Definition {
    kind: "database.write",
    fence: read::fence,
    steps: &[
        read::INSPECT,
        worker::StepDefinition {
            name: "write-row",
            action: Action::PostgresRowUpdate,
            budget_ms: 60_000,
            resend_ms: 35_000,
            order_input: |intent, previous| {
                Ok(json!({
                    "run":read::run(intent, previous, 5432)?,"database":intent["database"],
                    "schema":intent["schema"],"table":intent["table"],
                    "key_column":intent["key_column"],"value_column":intent["value_column"],
                }))
            },
            evidence: |_, _, outcome| {
                let output = read::output(outcome)?;
                let count = output["row_count"].as_u64().filter(|count| *count <= 1)?;
                (output["committed"] == true)
                    .then_some(json!({"backend":"active","row_count":count,"truncated":false}))
            },
            failure_code: |code| {
                if code == Some("postgres.write_outcome_unknown") {
                    "database.write_outcome_unknown"
                } else {
                    "database.query_failed"
                }
            },
        },
    ],
    project: read::project_result,
    project_failure: Some(|_, _, _, _, _| Box::pin(async { Ok("Run the write") })),
};
