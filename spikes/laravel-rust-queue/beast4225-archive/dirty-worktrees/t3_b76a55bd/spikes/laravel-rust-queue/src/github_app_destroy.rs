//! The GitHub App Destroy command mounted only by the shared private settings writer.

use std::net::SocketAddr;

use laravel::{
    axum::{
        Json,
        extract::{ConnectInfo, Extension, rejection::JsonRejection},
        http::{HeaderMap, StatusCode},
        response::{IntoResponse, Response},
    },
    db::sqlx::{self, SqliteConnection},
};
use serde::{Deserialize, Serialize};

use crate::{
    firewall_ingress::PhpIngress,
    writable_gateway_sqlite::{TransactionError, WritableGatewaySqlite},
};

const APP: &str = "github.app";
const SELECT_APP: &str = "SELECT value FROM main.settings
    WHERE scope_type = ? AND scope_id = ? AND key = ?
      AND typeof(is_secret) = 'integer' AND is_secret = 0
      AND typeof(value) = 'text'
    LIMIT 1";
const DELETE_APP: &str = "DELETE FROM main.settings
    WHERE scope_type = ? AND scope_id = ? AND key IN (?, ?, ?, ?)";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DestroyRequest {
    app_id: i64,
    device: String,
    inode: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AppMetadata {
    app_id: i64,
    #[serde(rename = "slug")]
    _slug: String,
    #[serde(rename = "name")]
    _name: String,
    #[serde(rename = "owner")]
    _owner: String,
    #[serde(rename = "owner_type")]
    _owner_type: String,
    #[serde(rename = "url")]
    _url: String,
}

#[derive(Debug)]
enum Refusal {
    AppChanged,
    Sql(sqlx::Error),
}

impl From<sqlx::Error> for Refusal {
    fn from(error: sqlx::Error) -> Self {
        Self::Sql(error)
    }
}

#[derive(Serialize)]
struct Acknowledgment<'a> {
    outcome: &'static str,
    request_id: &'a str,
    app_id: i64,
}

pub(crate) async fn from_gateway(
    Extension(_ingress): Extension<PhpIngress>,
    ConnectInfo(_peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    request: Result<Json<DestroyRequest>, JsonRejection>,
) -> Response {
    let (Some(request_id), Ok(Json(request))) = (
        headers
            .get("x-orbit-request-id")
            .and_then(|value| value.to_str().ok())
            .filter(|value| uuid::Uuid::parse_str(value).is_ok()),
        request,
    ) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    trace("private_exchange");
    let (status, outcome) = match laravel::resolve::<WritableGatewaySqlite>().await {
        Ok(writer) => match writer
            .immediate(&request.device, &request.inode, async |connection| {
                delete_app(connection, request.app_id).await
            })
            .await
        {
            Ok(()) => {
                trace("commit_confirmed");
                (StatusCode::OK, "committed")
            }
            Err(TransactionError::Action(Refusal::AppChanged)) => {
                (StatusCode::CONFLICT, "app_changed")
            }
            Err(TransactionError::Action(Refusal::Sql(error))) => {
                tracing::warn!(request_id, sqlite_error = ?error.as_database_error().and_then(|error| error.code()), "GitHub App Destroy settings statement failed");
                (StatusCode::SERVICE_UNAVAILABLE, "write_failed")
            }
            Err(_) => (StatusCode::SERVICE_UNAVAILABLE, "write_failed"),
        },
        Err(_) => (StatusCode::SERVICE_UNAVAILABLE, "write_failed"),
    };
    (
        status,
        Json(Acknowledgment {
            outcome,
            request_id,
            app_id: request.app_id,
        }),
    )
        .into_response()
}

/// Invoked only inside an identity-qualified IMMEDIATE transaction. A refusal rolls it back.
async fn delete_app(connection: &mut SqliteConnection, expected: i64) -> Result<(), Refusal> {
    trace("immediate_transaction_entered");
    let stored: Option<String> = sqlx::query_scalar(SELECT_APP)
        .bind("gateway")
        .bind(0_i64)
        .bind(APP)
        .fetch_optional(&mut *connection)
        .await?;
    trace("metadata_select_completed");
    let app = stored
        .as_deref()
        .and_then(|value| serde_json::from_str::<AppMetadata>(value).ok());
    if !app.is_some_and(|app| app.app_id == expected) {
        return Err(Refusal::AppChanged);
    }
    sqlx::query(DELETE_APP)
        .bind("gateway")
        .bind(0_i64)
        .bind(APP)
        .bind("github.app.private_key")
        .bind("github.app.registration")
        .bind("github.app.installations")
        .execute(&mut *connection)
        .await?;
    trace("set_delete_completed");
    Ok(())
}

fn trace(event: &'static str) {
    if std::env::var_os("SPIKE_TRACE_GITHUB_APP_DESTROY").is_some() {
        eprintln!("github-app-destroy {event}");
    }
}
