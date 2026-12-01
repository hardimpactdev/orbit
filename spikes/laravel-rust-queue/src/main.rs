//! SendOperationOverdueAlert as a laravel-rust 0.1.1 application: a registered job on the framework's own Redis queue.
//!
//!   orbit-alerts alert:dispatch < alert.json      the producer PHP runs after commit: one native `dispatch`
//!   orbit-alerts queue:work [--concurrency N] ...  the framework's worker
//!   orbit-alerts queue:failed | queue:retry all    the framework's failed-job commands
//!
//! Environment (read explicitly, nothing else): REDIS_URL, REDIS_DB, DB_DATABASE (the Gateway SQLite file, for
//! Activity rows), SPIKE_NATIVE_DB (this app's SQLite file, for `rust_failed_jobs`), ORBIT_RELEASE_ALERT_WEBHOOK_URL,
//! ORBIT_RELEASE_ALERT_WEBHOOK_SECRET.

mod php_json;

use std::io::Read as _;
use std::process::ExitCode;

use hmac::{Hmac, Mac};
use laravel::Application;
use laravel::config::database::ConnectionConfig as DatabaseConnection;
use laravel::config::queue::{DatabaseFailedJobs, RedisQueue};
use laravel::config::redis::ConnectionConfig;
use laravel::console::{Console, clap};
use laravel::queue::{Attempt, Queueable, job};
use laravel::time::ToSpan;
use serde_json::{Map, Value, json};
use sha2::Sha256;

/// The queue this job owns, beside the Gateway's six. A dedicated name keeps the framework's keys
/// (`queues:{orbit-alerts}...`) apart from Laravel's `orbit-gateway:queues:*`.
const QUEUE: &str = "orbit-alerts";

#[derive(Queueable)]
pub struct SendOperationOverdueAlert {
    pub payload: Map<String, Value>,
}

#[job(name = "orbit.operation_overdue_alert", queue = "orbit-alerts", tries = 1, timeout = 30.seconds())]
impl SendOperationOverdueAlert {
    /// OperationOverdueAlerts::send(): a running Activity row, the webhook, then the outcome on the row. As in PHP, a
    /// failed Activity write is reported and the webhook still goes out; the job itself never fails.
    async fn handle(self, attempt: &Attempt) -> laravel::Result<()> {
        let activity = match record_running(&self.payload).await {
            Ok(id) => id,
            Err(error) => {
                tracing::error!(%error, "activity insert failed");
                None
            }
        };
        let receipt = send(&self.payload).await;
        tracing::info!(attempt = attempt.number(), outcome = %receipt["outcome"], "overdue alert");
        if let Some(id) = activity
            && let Err(error) = record_outcome(id, self.payload, receipt).await
        {
            tracing::error!(%error, "activity update failed");
        }
        Ok(())
    }
}

fn now() -> String {
    laravel::time::Timestamp::now().strftime("%Y-%m-%d %H:%M:%S").to_string()
}

async fn record_running(payload: &Map<String, Value>) -> laravel::Result<Option<i64>> {
    let request_id = payload.get("request_id").and_then(Value::as_str).unwrap_or_default().to_owned();
    let at = now();
    laravel::db::connection("gateway")?
        .query(
            "insert into activity_log (log_name, description, command, request_id, status, properties, created_at, updated_at)
             values ('operations', 'operation.overdue', 'operation:overdue-alert', ?, 'running', ?, ?, ?) returning id",
        )
        .bind(request_id)
        .bind(php_json::encode(&Value::Object(payload.clone())))
        .bind(at.clone())
        .bind(at)
        .insert_returning_id()
        .await
}

async fn record_outcome(id: i64, mut payload: Map<String, Value>, receipt: Value) -> laravel::Result<()> {
    let failed = receipt["outcome"] == "failed";
    payload.insert("webhook".into(), receipt);
    laravel::db::connection("gateway")?
        .query("update activity_log set status = ?, error_code = ?, properties = ?, updated_at = ? where id = ?")
        .bind(if failed { "failed" } else { "succeeded" })
        .bind(failed.then_some("operation.alert_webhook_failed"))
        .bind(php_json::encode(&Value::Object(payload)))
        .bind(now())
        .bind(id)
        .statement()
        .await?;
    Ok(())
}

/// HttpReleaseAlertWebhook::send() → ReleaseAlertStep::toArray(): HMAC-SHA256 over "<timestamp>.<body>", 10 s.
async fn send(payload: &Map<String, Value>) -> Value {
    let (Ok(url), Ok(secret)) = (std::env::var("ORBIT_RELEASE_ALERT_WEBHOOK_URL"), std::env::var("ORBIT_RELEASE_ALERT_WEBHOOK_SECRET")) else {
        return json!({"outcome": "skipped", "reason": "not_configured"});
    };
    let Ok(body) = serde_json::to_string(payload) else { return json!({"outcome": "failed", "reason": "error"}) };
    let timestamp = laravel::time::Timestamp::now().as_second().to_string();
    let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(secret.as_bytes()) else { return json!({"outcome": "failed", "reason": "error"}) };
    mac.update(format!("{timestamp}.{body}").as_bytes());
    let signature = format!("sha256={}", hex::encode(mac.finalize().into_bytes()));
    let sent = laravel::http::client::post(url)
        .timeout(10.seconds())
        .header("X-Orbit-Timestamp", &timestamp)
        .header("X-Orbit-Signature", &signature)
        .body(body, "application/json")
        .send()
        .await;
    match sent {
        Ok(response) if response.successful() => json!({"outcome": "done"}),
        Ok(response) => json!({"outcome": "failed", "reason": "rejected", "http_status": response.status().as_u16()}),
        Err(_) => json!({"outcome": "failed", "reason": "unreachable"}),
    }
}

/// Reads one alert payload (a JSON object) from stdin and dispatches it natively.
#[derive(clap::Parser)]
#[command(name = "alert:dispatch")]
struct DispatchAlert;

#[laravel::console::command]
impl DispatchAlert {
    async fn handle(self, console: &mut Console) -> laravel::Result<()> {
        let mut input = String::new();
        std::io::stdin().read_to_string(&mut input).map_err(|e| laravel::abort_with(400, e.to_string()))?;
        let Ok(Value::Object(payload)) = serde_json::from_str::<Value>(&input) else {
            return Err(laravel::abort_with(400, "stdin must hold one JSON object"));
        };
        laravel::queue::dispatch(SendOperationOverdueAlert { payload }).await?;
        console.info("dispatched");
        Ok(())
    }
}

fn var(name: &str, default: &str) -> String {
    std::env::var(name).ok().filter(|v| !v.is_empty()).unwrap_or_else(|| default.to_owned())
}

fn main() -> ExitCode {
    let redis = var("REDIS_URL", "redis://127.0.0.1:6379");
    let database: u32 = var("REDIS_DB", "2").parse().unwrap_or(2);
    let gateway_db = var("DB_DATABASE", "gateway.sqlite");
    let native_db = var("SPIKE_NATIVE_DB", "native.sqlite");
    Application::configure()
        // laravel-rust reads Laravel's variable names (LOG_CHANNEL, DB_*, REDIS_*, QUEUE_CONNECTION) with its own
        // allowed values, so the Gateway's environment (LOG_CHANNEL=single) stops it booting. Start from an empty
        // environment and configure only what this binary names above.
        .replace_env(laravel::config::Env::default())
        .with_config(move |config, _| {
            config.redis.add_connection("default", ConnectionConfig::new(redis).database(database));
            config.database.add_connection("gateway", DatabaseConnection::new(format!("sqlite://{gateway_db}")));
            config.database.add_connection("native", DatabaseConnection::new(format!("sqlite://{native_db}?mode=rwc")));
            config.database.default = "native".into();
            config.queue.default = "redis".into();
            config.queue.add_connection("redis", RedisQueue::new().queue(QUEUE));
            config.queue.failed = DatabaseFailedJobs::new().connection("native").table("rust_failed_jobs").into();
        })
        .with_commands(|commands, _| {
            commands.add::<DispatchAlert>();
        })
        .run()
}
