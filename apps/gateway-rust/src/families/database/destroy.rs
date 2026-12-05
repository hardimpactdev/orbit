//! `DELETE /api/v1/database-connections/{database_connection}`: the route and the connection it names. The managed removal
//! runs on the executor ([`worker`]); its admission is in `public_destroy.rs`.

use laravel::axum::http::StatusCode;
use laravel::{db::AnyTransaction, routing::Routing};
use serde_json::json;

use super::public_destroy;
use crate::activity_http::{Answer, error};

pub(super) mod worker;

pub(super) const KIND: &str = "database.destroy";

pub(super) fn register(routing: &mut Routing) {
    routing.api(|route| {
        route.delete(
            "/v1/database-connections/{database_connection}",
            public_destroy::dispatch,
        );
    });
}

pub(super) fn connection_missing() -> Answer {
    error(
        StatusCode::NOT_FOUND,
        "http.404",
        "Resource not found.",
        json!([]),
    )
}

/// The connection a removal names, with its server and whether an Instance attaches it.
#[derive(laravel::db::FromRow)]
pub(super) struct Connection {
    pub id: i64,
    pub server_id: Option<i64>,
    pub database: Option<String>,
    pub username: Option<String>,
    pub(super) test_database: Option<String>,
    pub(super) test_processes: Option<i64>,
    pub(super) attached: i64,
}

pub(super) async fn connection(
    tx: &mut AnyTransaction<'_>,
    slug: &str,
) -> laravel::Result<Option<Connection>> {
    tx.query("select c.id,c.database,c.username,c.test_database,c.test_processes,c.database_server_id as server_id,
        exists (select 1 from database_connection_targets t where t.database_connection_id=c.id) as attached
        from database_connections c where c.slug=?")
        .bind(slug).select_one_as().await
}
