//! gateway-rust-worker: works SendOperationOverdueAlert from the Gateway's Laravel Redis queue.
//!
//! Works the queues in SPIKE_QUEUES until SIGTERM, then finishes the jobs in hand.
//!
//! Environment: see bin/env.sh and README.md.

mod job;
mod php;
mod queue;

use anyhow::{anyhow, bail, Context, Result};
use rusqlite::Connection;
use serde_json::Value;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use queue::{LaravelQueue, Reserved};

fn env(name: &str, default: &str) -> String {
    std::env::var(name).ok().filter(|v| !v.is_empty()).unwrap_or_else(|| default.to_owned())
}

struct Shared {
    queue: LaravelQueue,
    queues: Vec<String>,
    redis: redis::Client,
    db_path: String,
    webhook: job::Webhook,
    stopping: AtomicBool,
    stop_when_empty: bool,
    done: AtomicU64,
    failed: AtomicU64,
}

#[tokio::main]
async fn main() -> Result<()> {
    let queue = LaravelQueue {
        prefix: env("SPIKE_REDIS_PREFIX", "orbit-gateway:"),
        retry_after: env("SPIKE_RETRY_AFTER", "1800").parse()?,
        block_for: env("SPIKE_BLOCK_FOR", "5").parse()?,
        migration_batch: -1,
    };
    let redis = redis::Client::open(env("SPIKE_REDIS_URL", "redis://127.0.0.1:6379/1"))?;

    let shared = Arc::new(Shared {
        queue,
        queues: env("SPIKE_QUEUES", "rust-tasks").split(',').map(str::to_owned).collect(),
        redis,
        db_path: std::env::var("DB_DATABASE").context("DB_DATABASE")?,
        webhook: job::Webhook {
            url: std::env::var("ORBIT_RELEASE_ALERT_WEBHOOK_URL").ok(),
            secret: std::env::var("ORBIT_RELEASE_ALERT_WEBHOOK_SECRET").ok(),
            client: job::client()?,
        },
        stopping: AtomicBool::new(false),
        stop_when_empty: env("SPIKE_STOP_WHEN_EMPTY", "0") == "1",
        done: AtomicU64::new(0),
        failed: AtomicU64::new(0),
    });

    let workers: usize = env("SPIKE_WORKERS", "3").parse()?;
    let started = Instant::now();
    eprintln!("gateway-rust-worker: {workers} workers on {:?}, retry_after {}s", shared.queues, shared.queue.retry_after);

    let signals = Arc::clone(&shared);
    tokio::spawn(async move {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("SIGTERM handler");
        tokio::select! { _ = term.recv() => {}, _ = tokio::signal::ctrl_c() => {} }
        eprintln!("gateway-rust-worker: stopping after the jobs in hand");
        signals.stopping.store(true, Ordering::SeqCst);
    });

    let mut handles = Vec::new();
    for n in 0..workers {
        let shared = Arc::clone(&shared);
        handles.push(tokio::spawn(async move {
            if let Err(e) = work(n, &shared).await {
                eprintln!("worker {n}: {e:#}");
            }
        }));
    }
    for h in handles {
        h.await?;
    }
    eprintln!(
        "gateway-rust-worker: done {} failed {} in {:.1} ms",
        shared.done.load(Ordering::SeqCst),
        shared.failed.load(Ordering::SeqCst),
        started.elapsed().as_secs_f64() * 1000.0
    );
    Ok(())
}

fn open_db(path: &str) -> Result<Connection> {
    let db = Connection::open(path)?;
    // config/database.php: busy_timeout 5000, WAL, synchronous NORMAL, foreign keys.
    db.busy_timeout(Duration::from_millis(5000))?;
    db.pragma_update(None, "journal_mode", "WAL")?;
    db.pragma_update(None, "synchronous", "NORMAL")?;
    db.pragma_update(None, "foreign_keys", "ON")?;
    Ok(db)
}

/// One worker: its own Redis connection (BLPOP holds it) and its own SQLite connection, like one horizon:work.
/// A Redis error never ends the worker: like Horizon, it logs, waits a second and reconnects.
async fn work(n: usize, shared: &Shared) -> Result<()> {
    // rusqlite::Connection is Send but not Sync; a Mutex makes the worker future Send for tokio::spawn.
    let db = Mutex::new(open_db(&shared.db_path)?);
    let mut con = None;
    while !shared.stopping.load(Ordering::SeqCst) {
        let c = match con.as_mut() {
            Some(c) => c,
            None => match shared.redis.get_multiplexed_async_connection().await {
                Ok(c) => con.insert(c),
                Err(e) => {
                    eprintln!("worker {n}: redis unavailable: {e}");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                }
            },
        };
        let mut popped = Ok(None);
        for q in &shared.queues {
            popped = shared.queue.pop(c, q).await;
            if !matches!(popped, Ok(None)) {
                break;
            }
        }
        let reserved = match popped {
            Ok(r) => r,
            Err(e) => {
                eprintln!("worker {n}: pop failed, reconnecting: {e:#}");
                con = None;
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
        };
        let Some(reserved) = reserved else {
            if shared.stop_when_empty {
                break;
            }
            continue;
        };
        let started = Instant::now();
        let outcome = run(&db, shared, &reserved).await;
        // An ack that cannot reach Redis leaves the reservation; after retry_after it returns with attempts 2 and
        // fails as MaxAttemptsExceeded without running again, as in Laravel.
        let acked = shared.queue.delete_reserved(c, &reserved).await;
        if let Err(e) = &acked {
            eprintln!("worker {n}: ack failed, the reservation expires after retry_after: {e:#}");
            con = None;
        }
        match outcome {
            Ok(name) => {
                shared.done.fetch_add(1, Ordering::SeqCst);
                eprintln!("worker {n}: {name} {:.2}ms DONE", started.elapsed().as_secs_f64() * 1000.0);
            }
            Err(e) => {
                // tries = 1 for every Gateway job: a failure is final. Same order as Laravel: delete, then log failed.
                if acked.is_ok() {
                    record_failed(&db, &reserved, &format!("{e:#}"))?;
                }
                shared.failed.fetch_add(1, Ordering::SeqCst);
                eprintln!("worker {n}: FAIL {:.2}ms {e:#}", started.elapsed().as_secs_f64() * 1000.0);
            }
        }
    }
    Ok(())
}

/// Worker::process(): max attempts first, then the handler under the payload's timeout.
async fn run(db: &Mutex<Connection>, shared: &Shared, reserved: &Reserved) -> Result<String> {
    let payload: Value = serde_json::from_str(&reserved.reserved)?;
    let name = payload["displayName"].as_str().unwrap_or("?").to_owned();
    let attempts = payload["attempts"].as_u64().unwrap_or(0);
    if let Some(max) = payload["maxTries"].as_u64().filter(|m| *m > 0) {
        if attempts > max {
            bail!("Illuminate\\Queue\\MaxAttemptsExceededException: {name} has been attempted too many times.");
        }
    }
    if name != job::CLASS {
        bail!("{name} is not a job this worker owns");
    }
    let command = payload["data"]["command"].as_str().ok_or_else(|| anyhow!("no data.command (encrypted job?)"))?;
    let object = php::unserialize(command.as_bytes())?;
    let Value::Object(alert) = object.prop("payload").ok_or_else(|| anyhow!("no payload property"))?.to_json()? else {
        bail!("payload is not an array");
    };
    let timeout = Duration::from_secs(payload["timeout"].as_u64().unwrap_or(60));
    tokio::time::timeout(timeout, job::handle(db, &shared.webhook, alert))
        .await
        .map_err(|_| anyhow!("Illuminate\\Queue\\TimeoutExceededException: {name} has timed out."))??;
    Ok(name)
}

/// DatabaseUuidFailedJobProvider::log().
fn record_failed(db: &Mutex<Connection>, reserved: &Reserved, exception: &str) -> Result<()> {
    let payload: Value = serde_json::from_str(&reserved.reserved)?;
    let uuid = payload["uuid"].as_str().map_or_else(|| uuid::Uuid::new_v4().to_string(), str::to_owned);
    tokio::task::block_in_place(|| {
        let db = db.lock().expect("one job holds a worker's connection at a time");
        db.execute(
            "insert into failed_jobs (uuid, connection, queue, payload, exception, failed_at) values (?1, 'gateway', ?2, ?3, ?4, ?5)",
            rusqlite::params![uuid, reserved.queue, reserved.reserved, exception, chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string()],
        )
    })?;
    Ok(())
}
