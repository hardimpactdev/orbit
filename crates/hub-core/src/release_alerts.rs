//! Release alerts for automatic production deployments: records a `release:alert` Activity entry (which also publishes
//! `activity.created` over NATS realtime events) and optionally posts a signed webhook when
//! `ORBIT_RELEASE_ALERT_WEBHOOK_URL` and `ORBIT_RELEASE_ALERT_WEBHOOK_SECRET` are configured.
//!
//! Ported from Orbit's `App\Domain\Releases\{ReleaseAlertKind, GatewayReleaseAlertNotifier}`,
//! `App\Infrastructure\Releases\HttpReleaseAlertWebhook`, and `App\Domain\Instances\Deployment\AutomaticDeployAlerts`.
//! Left out: the autonomous factory's `ProblemCollector` (that belongs to Extension 6).

use std::fmt;
use std::time::{Duration, Instant};

use chrono::Utc;
use hmac::{Hmac, Mac};
use laravel::http::client::{self, reqwest};
use serde_json::{Value, json};
use sha2::Sha256;
use uuid::Uuid;

use crate::{
    AppState,
    db::{
        activities::{self as adb, NewActivity},
        projects::Project,
    },
};

type HmacSha256 = Hmac<Sha256>;

/// Maximum summary length stored on an alert, matching Orbit's `GatewayReleaseAlertNotifier::SummaryLimit`.
const SUMMARY_LIMIT: usize = 1000;
/// Webhook timeouts, matching Orbit's `HttpReleaseAlertWebhook`.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Activity command recorded for every release alert, matching Orbit.
const COMMAND: &str = "release:alert";

/// Optional signed webhook settings (`ORBIT_RELEASE_ALERT_WEBHOOK_URL` and `ORBIT_RELEASE_ALERT_WEBHOOK_SECRET`).
/// Both URL and secret are redacted in `Debug` because a webhook URL is itself a credential.
#[derive(Clone)]
pub struct WebhookConfig {
    pub url: String,
    pub secret: String,
}

impl WebhookConfig {
    pub fn from_env() -> anyhow::Result<Option<Self>> {
        let read = |key| std::env::var(key).ok().filter(|value| !value.is_empty());
        match (
            read("ORBIT_RELEASE_ALERT_WEBHOOK_URL"),
            read("ORBIT_RELEASE_ALERT_WEBHOOK_SECRET"),
        ) {
            (None, None) => Ok(None),
            (Some(url), Some(secret)) => {
                let url = reqwest::Url::parse(&url)
                    .ok()
                    .filter(|url| matches!(url.scheme(), "http" | "https") && url.host().is_some())
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "ORBIT_RELEASE_ALERT_WEBHOOK_URL must be an HTTP or HTTPS URL"
                        )
                    })?;
                Ok(Some(Self {
                    url: url.into(),
                    secret,
                }))
            }
            _ => anyhow::bail!(
                "set both ORBIT_RELEASE_ALERT_WEBHOOK_URL and ORBIT_RELEASE_ALERT_WEBHOOK_SECRET, or neither"
            ),
        }
    }
}

impl fmt::Debug for WebhookConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebhookConfig")
            .field("url", &orbit_redact::REDACTED)
            .field("secret", &orbit_redact::REDACTED)
            .finish()
    }
}

/// The kind of automatic deployment release alert, matching Orbit's `ReleaseAlertKind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlertKind {
    Failed,
    Stalled,
    Paused,
}

impl AlertKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Failed => "instance_deploy_failed",
            Self::Stalled => "instance_deploy_stalled",
            Self::Paused => "instance_deploy_paused",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Failed => "Automatic deployment failed",
            Self::Stalled => "Automatic deployment stalled",
            Self::Paused => "Automatic deployment paused",
        }
    }
}

/// One automatic-deployment release alert to record and (when configured) deliver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Alert {
    pub kind: AlertKind,
    pub instance_id: i64,
    pub node: String,
    pub repository: String,
    pub sha: String,
    pub release_id: Option<String>,
    pub summary: String,
}

/// Outcome of the optional webhook delivery step.
#[derive(Debug, Clone, PartialEq, Eq)]
enum WebhookStep {
    Skipped(&'static str),
    Done,
    Failed {
        reason: &'static str,
        status: Option<u16>,
    },
}

impl WebhookStep {
    fn failed(&self) -> bool {
        matches!(self, Self::Failed { .. })
    }

    fn to_json(&self) -> Value {
        match self {
            Self::Skipped(reason) => json!({"outcome": "skipped", "reason": reason}),
            Self::Done => json!({"outcome": "done"}),
            Self::Failed { reason, status } => {
                let mut v = json!({"outcome": "failed", "reason": reason});
                if let Some(code) = status {
                    v["status"] = json!(code);
                }
                v
            }
        }
    }
}

/// Repository identifier for alert subjects: `owner/repo` for GitHub Projects, else the Project's slug.
pub fn repository_name(project: &Project) -> String {
    if let Some(identity) = project.repository_identity.as_deref() {
        return identity
            .strip_prefix("github.com/")
            .unwrap_or(identity)
            .to_owned();
    }
    project.slug.clone()
}

/// Raises a release alert: posts the optional signed webhook and writes a `release:alert` Activity entry.
/// Runs outside database transactions; failures are logged and never abort the caller's tick.
pub async fn notify(state: &AppState, alert: &Alert) {
    let summary = format_summary(&alert.summary);
    let subject = json!({
        "target": format!("instance:{}", alert.instance_id),
        "repository": alert.repository,
        "sha": alert.sha,
        "release_id": alert.release_id,
    });
    let row = Row {
        path: format!("/api/v1/instances/{}/auto-deploy", alert.instance_id),
        target_node: Some(alert.node.clone()),
        target_type: "instance",
        target_id: alert.instance_id.to_string(),
        operation_id: None,
    };
    let text = format_text(alert, &summary);
    raise(state, alert.kind.as_str(), subject, summary, text, row).await;
}

/// Raises an alert about the provider rollout `operation`, as [`notify`] does. `kind` names what needs a person.
pub async fn notify_rollout(state: &AppState, kind: &'static str, operation: Uuid, summary: &str) {
    let summary = format_summary(summary);
    let subject = json!({"target": format!("operation:{operation}")});
    let row = Row {
        path: format!("/api/v1/operations/{operation}"),
        target_node: None,
        target_type: "operation",
        target_id: operation.to_string(),
        operation_id: Some(operation),
    };
    let text = escape(&format!("Provider rollout needs attention: {summary}"));
    raise(state, kind, subject, summary, text, row).await;
}

/// Raises the alert that the CLIs `node` and maybe other machines run have no known baseline, as [`notify`] does.
pub async fn notify_baseline(state: &AppState, node: &str, summary: &str) {
    let summary = format_summary(summary);
    let subject = json!({"target": format!("node:{node}")});
    let row = Row {
        path: format!("/api/v1/nodes/{node}"),
        target_node: Some(node.to_owned()),
        target_type: "node",
        target_id: node.to_owned(),
        operation_id: None,
    };
    let text = escape(&format!("Provider rollout needs attention: {summary}"));
    raise(
        state,
        "provider_rollout_unknown_baseline",
        subject,
        summary,
        text,
        row,
    )
    .await;
}

/// What an alert's Activity row names.
struct Row {
    path: String,
    target_node: Option<String>,
    target_type: &'static str,
    target_id: String,
    operation_id: Option<Uuid>,
}

async fn raise(
    state: &AppState,
    kind: &'static str,
    subject: Value,
    summary: String,
    text: String,
    about: Row,
) {
    let started = Instant::now();
    let request_id = Uuid::new_v4().to_string();
    let occurred_at = Utc::now();
    let details = json!({
        "kind": kind,
        "subject": subject,
        "summary": summary,
    });
    let webhook = match &state.release_alert_webhook {
        None => WebhookStep::Skipped("not_configured"),
        Some(cfg) => {
            let payload = json!({
                "event": "release.alert",
                "kind": kind,
                "subject": details["subject"],
                "summary": summary,
                "text": text,
                "occurred_at": occurred_at.format("%Y-%m-%dT%H:%M:%SZ").to_string(),
                "request_id": request_id,
            });
            send_webhook(cfg, &payload, occurred_at.timestamp()).await
        }
    };
    let error_code = webhook
        .failed()
        .then(|| "release.alert_webhook_failed".to_owned());
    let mut properties = details;
    properties["webhook"] = webhook.to_json();
    let row = NewActivity {
        request_id,
        command: COMMAND.to_owned(),
        method: "INTERNAL".to_owned(),
        path: about.path,
        status: if error_code.is_some() {
            "failed"
        } else {
            "succeeded"
        },
        http_status: None,
        error_code,
        message: Some(summary),
        caller_node: None,
        caller_ip: None,
        target_node: about.target_node,
        target_type: Some(about.target_type.to_owned()),
        target_id: Some(about.target_id.clone()),
        operation_id: about.operation_id.map(|id| id.to_string()),
        duration_ms: i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX),
        properties,
        created_at: occurred_at,
    };
    if let Err(err) = adb::insert(&row).await {
        tracing::error!(%err, target = about.target_id, kind, "record release alert Activity");
    }
}

fn format_summary(raw: &str) -> String {
    let redacted = orbit_redact::redact_text(raw);
    let trimmed = redacted.trim();
    if trimmed.chars().count() <= SUMMARY_LIMIT {
        trimmed.to_owned()
    } else {
        let truncated: String = trimmed.chars().take(SUMMARY_LIMIT).collect();
        format!("{truncated}...")
    }
}

/// One chat line, Slack-escaped (`&`, `<`, `>`), matching Orbit's `GatewayReleaseAlertNotifier::text`.
fn format_text(alert: &Alert, summary: &str) -> String {
    let short_sha = alert.sha.get(..12).unwrap_or(&alert.sha);
    let collapsed = summary.split_whitespace().collect::<Vec<_>>().join(" ");
    let line = format!(
        "{} for instance:{} {}@{}: {}",
        alert.kind.label(),
        alert.instance_id,
        alert.repository,
        short_sha,
        collapsed,
    );
    escape(&line)
}

fn escape(line: &str) -> String {
    line.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// HMAC-SHA256 signature of `{timestamp}.{body}` as lowercase hex, matching `HttpReleaseAlertWebhook`.
pub fn sign(timestamp: i64, body: &str, secret: &str) -> String {
    let mut mac =
        HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC accepts keys of any length");
    mac.update(format!("{timestamp}.{body}").as_bytes());
    let bytes = mac.finalize().into_bytes();
    let mut hex = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(hex, "{b:02x}");
    }
    hex
}

async fn send_webhook(cfg: &WebhookConfig, payload: &Value, timestamp: i64) -> WebhookStep {
    let Ok(body) = serde_json::to_string(payload) else {
        return WebhookStep::Failed {
            reason: "error",
            status: None,
        };
    };
    let signature = sign(timestamp, &body, &cfg.secret);
    match client::Client::for_provider()
        .configure_transport(reqwest::ClientBuilder::http1_only)
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        .post(&cfg.url)
        .redact_url()
        .header("X-Orbit-Timestamp", timestamp.to_string())
        .header("X-Orbit-Signature", format!("sha256={signature}"))
        .body(body, "application/json")
        .await
    {
        Ok(res) if res.successful() => WebhookStep::Done,
        Ok(res) => WebhookStep::Failed {
            reason: "rejected",
            status: Some(res.status().as_u16()),
        },
        Err(client::Error::Connection(_)) => WebhookStep::Failed {
            reason: "unreachable",
            status: None,
        },
        Err(_) => WebhookStep::Failed {
            reason: "error",
            status: None,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_redacts_secrets_and_truncates_at_limit() {
        let long = format!("Bearer abcdefgh12345678 {}", "x".repeat(SUMMARY_LIMIT + 50));
        let formatted = format_summary(&long);
        assert!(!formatted.contains("abcdefgh12345678"), "{formatted}");
        assert!(formatted.ends_with("..."));
        assert_eq!(formatted.chars().count(), SUMMARY_LIMIT + 3);
    }

    #[test]
    fn slack_text_escapes_markup_and_collapses_whitespace() {
        let alert = Alert {
            kind: AlertKind::Failed,
            instance_id: 7,
            node: "prod".into(),
            repository: "acme/shop".into(),
            sha: "a".repeat(40),
            release_id: Some("deployment-4".into()),
            summary: "failed <step> & \n  retry".into(),
        };
        let text = format_text(&alert, &alert.summary);
        assert_eq!(
            text,
            "Automatic deployment failed for instance:7 acme/shop@aaaaaaaaaaaa: failed &lt;step&gt; &amp; retry"
        );
    }

    #[test]
    fn hmac_signature_matches_sha256_of_timestamp_and_body() {
        assert_eq!(
            sign(1_700_000_000, r#"{"event":"release.alert"}"#, "topsecret"),
            "e59b6c13ffc229de845751a8d54a381550342ae1507c4243d75a3ddf0b1a22ef"
        );
    }

    #[test]
    fn webhook_config_debug_redacts_url_and_secret() {
        let cfg = WebhookConfig {
            url: "https://hooks.slack.com/services/T0/B0/SECRET".into(),
            secret: "hunter2".into(),
        };
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("hooks.slack.com"), "{dbg}");
        assert!(!dbg.contains("hunter2"), "{dbg}");
    }
}
