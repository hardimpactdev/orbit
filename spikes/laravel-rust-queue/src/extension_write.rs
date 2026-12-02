//! Documents Enable and Disable on the retained private Gateway writer.

use std::net::SocketAddr;

use laravel::{
    axum::{
        Json,
        extract::{ConnectInfo, Extension, rejection::JsonRejection},
        http::{HeaderMap, StatusCode},
        response::{IntoResponse, Response},
    },
    db::sqlx::{self, Connection, QueryBuilder, Row, Sqlite, sqlite::SqliteConnection},
    time::{Timestamp, civil, tz::TimeZone},
};
use serde::Serialize;

use crate::{
    firewall_ingress::PhpIngress,
    gateway_sqlite_file::StoreIdentity,
    gateway_sqlite_write::{WriteError, Writer},
};

const SCOPE: &str = "gateway";
const SCOPE_ID: i64 = 0;
const KEY: &str = "extension.documents.enabled";
const SELECT: &str = "SELECT id, value, is_secret, created_at, updated_at FROM main.settings
    WHERE scope_type = ? AND scope_id = ? AND key = ? LIMIT 1";
const INSERT: &str = "INSERT INTO main.settings
    (scope_type, scope_id, key, value, is_secret, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?)";
const DELETE: &str = "DELETE FROM main.settings WHERE scope_type = ? AND scope_id = ? AND key = ?";
const DATE_FORMAT: &str = "%Y-%m-%d %H:%M:%S";

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    Inserted,
    Updated,
    AlreadyEnabled,
    Deleted,
    AlreadyAbsent,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Refusal {
    InvalidRequest,
    StoreIdentityMismatch,
    WriteFailed,
}

impl From<WriteError> for Refusal {
    fn from(error: WriteError) -> Self {
        match error {
            WriteError::StoreIdentityMismatch => Self::StoreIdentityMismatch,
            WriteError::WriteFailed => Self::WriteFailed,
        }
    }
}

#[derive(Serialize)]
struct Acknowledgment<'a> {
    kind: Outcome,
    request_id: &'a str,
}

async fn enable(connection: &mut SqliteConnection) -> Result<Outcome, sqlx::Error> {
    let mut transaction = connection.begin_with("BEGIN IMMEDIATE").await?;
    match enable_in_transaction(&mut transaction).await {
        Ok(outcome) => {
            transaction.commit().await?;
            Ok(outcome)
        }
        Err(error) => {
            transaction.rollback().await?;
            Err(error)
        }
    }
}

async fn enable_in_transaction(connection: &mut SqliteConnection) -> Result<Outcome, sqlx::Error> {
    let row = sqlx::query(SELECT)
        .bind(SCOPE)
        .bind(SCOPE_ID)
        .bind(KEY)
        .fetch_optional(&mut *connection)
        .await?;
    let Some(row) = row else {
        let now = timestamp();
        sqlx::query(INSERT)
            .bind(SCOPE)
            .bind(SCOPE_ID)
            .bind(KEY)
            .bind("1")
            .bind(0_i64)
            .bind(&now)
            .bind(&now)
            .execute(connection)
            .await?;
        return Ok(Outcome::Inserted);
    };

    let id: i64 = row.try_get("id")?;
    let value: Option<String> = row.try_get("value")?;
    let protection: i64 = row.try_get("is_secret")?;
    let created: Option<String> = row.try_get("created_at")?;
    let updated: Option<String> = row.try_get("updated_at")?;
    if !matches!(protection, 0 | 1)
        || !valid_timestamp(created.as_deref())
        || !valid_timestamp(updated.as_deref())
    {
        return Err(sqlx::Error::Protocol(
            "unsupported extension setting shape".into(),
        ));
    }

    let value_changed = value.as_deref() != Some("1");
    let protection_changed = protection != 0;
    if !value_changed && !protection_changed {
        return Ok(Outcome::AlreadyEnabled);
    }

    let now = timestamp();
    let mut update = QueryBuilder::<Sqlite>::new("UPDATE main.settings SET ");
    let mut assignments = update.separated(", ");
    if value_changed {
        assignments.push("value = ").push_bind_unseparated("1");
    }
    if protection_changed {
        assignments
            .push("is_secret = ")
            .push_bind_unseparated(0_i64);
    }
    if updated.as_deref() != Some(now.as_str()) {
        assignments
            .push("updated_at = ")
            .push_bind_unseparated(&now);
    }
    let affected = update
        .push(" WHERE id = ")
        .push_bind(id)
        .build()
        .execute(connection)
        .await?
        .rows_affected();
    if affected != 1 {
        return Err(sqlx::Error::Protocol(
            "extension setting update did not settle one row".into(),
        ));
    }
    Ok(Outcome::Updated)
}

async fn disable(connection: &mut SqliteConnection) -> Result<Outcome, sqlx::Error> {
    let affected = sqlx::query(DELETE)
        .bind(SCOPE)
        .bind(SCOPE_ID)
        .bind(KEY)
        .execute(connection)
        .await?
        .rows_affected();
    match affected {
        0 => Ok(Outcome::AlreadyAbsent),
        1 => Ok(Outcome::Deleted),
        _ => Err(sqlx::Error::Protocol(
            "extension setting delete exceeded its unique key".into(),
        )),
    }
}

fn timestamp() -> String {
    Timestamp::now()
        .to_zoned_datetime(TimeZone::UTC)
        .strftime(DATE_FORMAT)
        .to_string()
}

fn valid_timestamp(value: Option<&str>) -> bool {
    value.is_none_or(|value| {
        civil::DateTime::strptime(DATE_FORMAT, value)
            .is_ok_and(|parsed| parsed.strftime(DATE_FORMAT).to_string() == value)
    })
}

pub(crate) async fn enable_from_gateway(
    Extension(_ingress): Extension<PhpIngress>,
    ConnectInfo(_peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    input: Result<Json<StoreIdentity>, JsonRejection>,
) -> Response {
    dispatch(headers, input, true).await
}

pub(crate) async fn disable_from_gateway(
    Extension(_ingress): Extension<PhpIngress>,
    ConnectInfo(_peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    input: Result<Json<StoreIdentity>, JsonRejection>,
) -> Response {
    dispatch(headers, input, false).await
}

async fn dispatch(
    headers: HeaderMap,
    input: Result<Json<StoreIdentity>, JsonRejection>,
    enabled: bool,
) -> Response {
    let Some(request_id) = headers
        .get("x-orbit-request-id")
        .and_then(|value| value.to_str().ok())
        .filter(|value| uuid::Uuid::parse_str(value).is_ok())
    else {
        return (StatusCode::BAD_REQUEST, Json(Refusal::InvalidRequest)).into_response();
    };
    let Ok(Json(identity)) = input else {
        return (StatusCode::BAD_REQUEST, Json(Refusal::InvalidRequest)).into_response();
    };

    let result = if let Ok(writer) = laravel::resolve::<Writer>().await {
        if enabled {
            writer
                .run(identity, request_id, |connection| {
                    Box::pin(enable(connection))
                })
                .await
        } else {
            writer
                .run(identity, request_id, |connection| {
                    Box::pin(disable(connection))
                })
                .await
        }
    } else {
        Err(WriteError::WriteFailed)
    };
    let response = match result {
        Ok(kind) => (StatusCode::OK, Json(Acknowledgment { kind, request_id })).into_response(),
        Err(error) => (StatusCode::SERVICE_UNAVAILABLE, Json(Refusal::from(error))).into_response(),
    };
    if std::env::var_os("SPIKE_TRACE_EXTENSION_WRITE").is_some() {
        let status = response.status().as_u16();
        let kind = match result {
            Ok(Outcome::Inserted) => "inserted",
            Ok(Outcome::Updated) => "updated",
            Ok(Outcome::AlreadyEnabled) => "already_enabled",
            Ok(Outcome::Deleted) => "deleted",
            Ok(Outcome::AlreadyAbsent) => "already_absent",
            Err(WriteError::StoreIdentityMismatch) => "store_identity_mismatch",
            Err(WriteError::WriteFailed) => "write_failed",
        };
        eprintln!("extension-writer-response {request_id} {status} {kind}");
    }
    response
}
