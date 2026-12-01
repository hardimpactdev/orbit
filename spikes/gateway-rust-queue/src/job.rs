//! SendOperationOverdueAlert::handle() → OperationOverdueAlerts::send() → HttpReleaseAlertWebhook::send(), ported.
//!
//! Not ported, on purpose (see README): the Activity model's observers. ActivityPropertiesObserver redacts
//! `properties` through CommandActivityInputSanitizer, and ActivityBroadcastObserver emits record notices. A raw
//! INSERT skips both.

use anyhow::Result;
use hmac::{Hmac, Mac};
use rusqlite::{params, Connection};
use std::sync::Mutex;
use serde_json::{json, Map, Value};
use sha2::Sha256;
use std::time::Duration;

use crate::php;

pub const CLASS: &str = "App\\Jobs\\Operations\\SendOperationOverdueAlert";

/// The webhook settings PHP reads from config('orbit.releases.alert_webhook_*').
#[derive(Debug, Clone)]
pub struct Webhook {
    pub url: Option<String>,
    pub secret: Option<String>,
    pub client: reqwest::Client,
}

/// ReleaseAlertStep::toArray().
fn step(outcome: &str, reason: Option<&str>, http_status: Option<u16>) -> Value {
    let mut s = Map::new();
    s.insert("outcome".into(), json!(outcome));
    if let Some(r) = reason {
        s.insert("reason".into(), json!(r));
    }
    if let Some(h) = http_status {
        s.insert("http_status".into(), json!(h));
    }
    Value::Object(s)
}

impl Webhook {
    /// HttpReleaseAlertWebhook::send(): never fails, returns the step.
    pub async fn send(&self, payload: &Map<String, Value>) -> Value {
        let (Some(url), Some(secret)) = (self.url.as_deref().filter(|u| !u.is_empty()), self.secret.as_deref().filter(|s| !s.is_empty())) else {
            return step("skipped", Some("not_configured"), None);
        };
        // JSON_UNESCAPED_SLASHES | JSON_UNESCAPED_UNICODE: serde_json's own form.
        let Ok(body) = serde_json::to_string(payload) else { return step("failed", Some("error"), None) };
        let timestamp = chrono::Utc::now().timestamp().to_string();
        let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(secret.as_bytes()) else { return step("failed", Some("error"), None) };
        mac.update(format!("{timestamp}.{body}").as_bytes());
        let signature = hex::encode(mac.finalize().into_bytes());
        let sent = self
            .client
            .post(url)
            .header("Content-Type", "application/json")
            .header("X-Orbit-Timestamp", timestamp)
            .header("X-Orbit-Signature", format!("sha256={signature}"))
            .body(body)
            .send()
            .await;
        match sent {
            Ok(r) if r.status().is_success() => step("done", None, None),
            Ok(r) => step("failed", Some("rejected"), Some(r.status().as_u16())),
            Err(e) if e.is_connect() || e.is_timeout() => step("failed", Some("unreachable"), None),
            Err(_) => step("failed", Some("error"), None),
        }
    }
}

fn stamp() -> String {
    chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

/// OperationOverdueAlerts::send(): a running Activity row, the webhook, then the outcome on the row. Like PHP, a
/// failed Activity write is reported and the webhook still goes out.
pub async fn handle(db: &Mutex<Connection>, webhook: &Webhook, payload: Map<String, Value>) -> Result<()> {
    let request_id = payload.get("request_id").and_then(Value::as_str).unwrap_or_default().to_owned();
    let now = stamp();
    // One guard per blocking section, dropped before the webhook's await.
    let created = tokio::task::block_in_place(|| {
        let db = db.lock().expect("one job holds a worker's connection at a time");
        db.execute(
            "insert into activity_log (log_name, description, command, request_id, status, properties, created_at, updated_at)
             values ('operations', 'operation.overdue', 'operation:overdue-alert', ?1, 'running', ?2, ?3, ?3)",
            params![request_id, php::json_encode(&Value::Object(payload.clone())), now],
        )?;
        Ok::<_, rusqlite::Error>(db.last_insert_rowid())
    });
    let activity = created.map_err(|e| eprintln!("activity insert failed: {e}")).ok();

    let receipt = webhook.send(&payload).await;

    if let Some(id) = activity {
        let failed = receipt["outcome"] == "failed";
        let mut properties = payload;
        properties.insert("webhook".into(), receipt);
        let updated = tokio::task::block_in_place(|| {
            let db = db.lock().expect("one job holds a worker's connection at a time");
            db.execute(
                "update activity_log set status = ?1, error_code = ?2, properties = ?3, updated_at = ?4 where id = ?5",
                params![
                    if failed { "failed" } else { "succeeded" },
                    failed.then_some("operation.alert_webhook_failed"),
                    php::json_encode(&Value::Object(properties)),
                    stamp(),
                    id
                ],
            )
        });
        if let Err(e) = updated {
            eprintln!("activity update failed: {e}");
        }
    }
    Ok(())
}

/// The HTTP client HttpReleaseAlertWebhook configures: 3 s connect, 10 s total, no redirects.
pub fn client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(3))
        .timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .build()?)
}
