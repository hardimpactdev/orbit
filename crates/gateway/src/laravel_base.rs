//! Step 0 of the move onto laravel-rust (dev/laravel-rust-move.md): proves the base the Gateway
//! needs before any handler moves. A laravel app boots from an environment with only the `APP_*`
//! encryption settings, opens SQLite in WAL mode, answers with the Gateway's error envelope from a
//! handler and from a group middleware.

use std::time::Duration;

use axum::{
    Json,
    http::{StatusCode, header},
};
use laravel::Application;
use laravel::config::{Env, database::ConnectionConfig};
use laravel::db::sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqliteSynchronous};
use laravel::http::{Next, Request, middleware};
use laravel::testing::prelude::*;
use serde_json::json;

use crate::api::ApiError;

#[middleware]
async fn bearer(request: Request, next: Next) -> laravel::http::Response {
    let given = request.header(header::AUTHORIZATION.as_str());
    if given == Some("Bearer t") {
        return next.run(request).await;
    }
    laravel::http::IntoResponse::into_response(ApiError::new(
        StatusCode::UNAUTHORIZED,
        "unauthorized",
        "missing or invalid bearer token",
    ))
}

async fn fails() -> Result<Json<serde_json::Value>, ApiError> {
    Err(ApiError::not_found("node x not found"))
}

async fn ok() -> Result<Json<serde_json::Value>, ApiError> {
    Ok(Json(json!({"data": "ok"})))
}

fn app(db: &std::path::Path) -> Application {
    let db = db.to_owned();
    Application::configure()
        .replace_env(Env::from_iter([(
            "APP_KEY",
            laravel::crypt::Encrypter::generate_key(laravel::crypt::Cipher::Aes256Cbc),
        )]))
        .with_config(move |config, _| {
            config.database.add_connection(
                "gateway",
                ConnectionConfig::sqlite(
                    SqliteConnectOptions::new()
                        .filename(&db)
                        .create_if_missing(true)
                        .journal_mode(SqliteJournalMode::Wal)
                        .synchronous(SqliteSynchronous::Normal)
                        .busy_timeout(Duration::from_secs(5)),
                ),
            );
            config.database.default = "gateway".into();
            config.app.url = "http://127.0.0.1:8080".into();
            config.server.host = "127.0.0.1".into();
            config.server.port = 8080;
        })
        .with_routing(|routing, _| {
            routing.routes(|route| {
                route.prefix("/api/v1").middleware(bearer).group(|route| {
                    route.get("/fails", fails);
                    route.get("/ok", ok);
                });
            });
        })
        .create()
}

#[test]
fn boots_with_wal_sqlite_and_the_gateway_envelope() {
    let dir = std::env::temp_dir().join(format!("orbit-laravel-base-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("gateway.db");
    let app = app(&db);
    laravel::testing::__run(app.clone().scope(async move || {
        laravel::db::query!("CREATE TABLE IF NOT EXISTS t (x INTEGER)")
            .statement()
            .await
            .unwrap();

        let res = app.get("/api/v1/ok").await;
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            res.json(),
            json!({"error": {"code": "unauthorized", "message": "missing or invalid bearer token"}})
        );

        let res = app.get("/api/v1/ok").token("t").await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.json(), json!({"data": "ok"}));

        let res = app.get("/api/v1/fails").token("t").await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            res.json(),
            json!({"error": {"code": "not_found", "message": "node x not found"}})
        );
    }));
    // SQLite header bytes 18 and 19 are 2 in WAL mode.
    let header = std::fs::read(&db).unwrap();
    assert_eq!(&header[18..20], &[2, 2]);
    std::fs::remove_dir_all(&dir).unwrap();
}
