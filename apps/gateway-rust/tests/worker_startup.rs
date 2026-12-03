use std::process::Command;

use laravel::db::sqlx::{self, Connection};
use tempfile::tempdir;

#[tokio::test]
async fn worker_requires_an_existing_gateway_database_and_a_readable_bus_seed() {
    let dir = tempdir().unwrap();
    let socket = dir.path().join("worker.sock");
    let gateway = dir.path().join("gateway.sqlite");
    let executable = std::env::var_os("NEXTEST_BIN_EXE_orbit-gateway")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_orbit-gateway").into());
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

#[test]
fn managed_listener_launcher_executes_without_private_credentials_or_php_providers() {
    let dir = tempdir().unwrap();
    // Intercept only the final exec and service account lookup. Boot the real Gateway.
    let probe = dir.path().join("probe.php");
    std::fs::write(&probe, r#"<?php
function posix_getpwnam($name) { return ['uid' => 1000]; }
function pcntl_exec($file, $argv, $env) {
    foreach (['ORBIT_EXECUTOR_SIGNING_KEY','APP_KEY','SPIKE_NATS_SEED_FILE','ORBIT_NATS_SEED',
        'ORBIT_RUST_CADDY_PROVIDER','ORBIT_RUST_BROADCAST_PROJECTOR','ORBIT_RUST_EXECUTOR_PROOF_PROVIDER'] as $name) {
        if (array_key_exists($name, $env)) { exit(5); }
    }
    exit($argv === ['serve'] && isset($env['ORBIT_RUST_LISTEN_SOCKET'], $env['ORBIT_RUST_ENGINE_SOCKET']) ? 0 : 6);
}"#).unwrap();
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let status = Command::new("php")
        .current_dir(root.join("../gateway"))
        .args(["-d", "disable_functions=pcntl_exec,posix_getpwnam", "-d"])
        .arg(format!("auto_prepend_file={}", probe.display()))
        .arg(root.join("../../swamp/ansible/files/gateway-web/orbit-gateway-rust-start.php"))
        .arg("serve")
        .env("RUNTIME_DIRECTORY", dir.path())
        .env("ORBIT_EXECUTOR_SIGNING_KEY", "fixture")
        .env("ORBIT_NATS_SEED", "fixture")
        .env("ORBIT_RUST_EXECUTOR_PROOF_PROVIDER", "fixture")
        .env("ORBIT_RUST_DIRECT_BROADCAST", "true")
        .status()
        .unwrap();
    assert!(status.success());
    assert!(!dir.path().join("nats.seed").exists());
}
