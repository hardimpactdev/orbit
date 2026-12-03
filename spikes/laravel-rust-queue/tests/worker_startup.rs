use std::process::Command;

use laravel::db::sqlx::{self, Connection};
use tempfile::tempdir;

#[tokio::test]
async fn worker_requires_an_existing_gateway_database_and_a_readable_bus_seed() {
    let dir = tempdir().unwrap();
    let socket = dir.path().join("worker.sock");
    let gateway = dir.path().join("gateway.sqlite");
    let executable = std::env::var_os("NEXTEST_BIN_EXE_orbit-gateway-laravel-rust-queue")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_orbit-gateway-laravel-rust-queue").into());
    let start = || {
        Command::new(&executable)
            .arg("engine:worker")
            .env("ORBIT_RUST_ENGINE_SOCKET", &socket)
            .env("SPIKE_NATS_SEED_FILE", dir.path().join("missing.seed"))
            .env("SPIKE_NATS_URL", "nats://127.0.0.1:1")
            .env("DB_DATABASE", &gateway)
            .env("SPIKE_NATIVE_DB", dir.path().join("native.sqlite"))
            .output()
            .unwrap()
    };

    let missing_db = start();
    assert!(!missing_db.status.success());
    assert!(!gateway.exists());
    assert!(!socket.exists());

    let options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(&gateway)
        .create_if_missing(true);
    let mut db = sqlx::SqliteConnection::connect_with(&options)
        .await
        .unwrap();
    sqlx::raw_sql(
        "create table operations (id integer primary key);
         create table operation_engine_steps (operation_id integer not null);",
    )
    .execute(&mut db)
    .await
    .unwrap();
    db.close().await.unwrap();

    let missing_seed = start();
    assert!(!missing_seed.status.success());
    let diagnostic = String::from_utf8_lossy(&missing_seed.stderr);
    assert!(
        diagnostic.contains("engine.bus_connect_failed"),
        "{diagnostic}"
    );
    assert!(!socket.exists());
}
