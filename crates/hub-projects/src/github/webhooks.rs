//! GitHub App webhook configuration and delivery history, authenticated with the App JWT.

use chrono::{DateTime, Utc};
use laravel::http::client::{
    PendingRequest,
    reqwest::{Method, StatusCode, Url, header::LINK},
};
use serde::Deserialize;
use serde_json::json;

use super::{Credentials, GitHubError, Result, request, send};

async fn app_request(
    api: &str,
    credentials: &Credentials,
    method: Method,
    path: &str,
) -> Result<PendingRequest> {
    // `request` already refuses redirects, so the App JWT never leaves GitHub's API.
    Ok(request(method, api, path).token(credentials.jwt().await?))
}

/// Changes the public webhook URL and signing secret as a single GitHub configuration update.
pub async fn update_hook_config(
    api: &str,
    credentials: &Credentials,
    url: &str,
    secret: &str,
) -> Result<()> {
    let response = send(
        app_request(api, credentials, Method::PATCH, "/app/hook/config")
            .await?
            .json(json!({
                "url": url,
                "content_type": "json",
                "secret": secret,
                "insecure_ssl": "0",
            })),
    )
    .await?;
    if response.successful() {
        Ok(())
    } else {
        Err(GitHubError::Unavailable)
    }
}

/// One attempt to deliver a GitHub App webhook.
#[derive(Debug, Deserialize)]
pub struct Delivery {
    pub id: u64,
    pub guid: String,
    pub delivered_at: DateTime<Utc>,
    pub redelivery: bool,
    pub status_code: u16,
    pub event: String,
    /// The installation the delivery was for; GitHub leaves it out for App-level events.
    #[serde(default)]
    pub installation_id: Option<i64>,
    /// The repository the delivery was for; GitHub leaves it out for events without one.
    #[serde(default)]
    pub repository_id: Option<i64>,
}

/// A page of attempts in GitHub's newest-first order.
#[derive(Debug)]
pub struct DeliveryPage {
    pub deliveries: Vec<Delivery>,
    pub next_cursor: Option<String>,
}

/// Reads one page of App deliveries. Only the cursor is taken from pagination links.
pub async fn list_hook_deliveries(
    api: &str,
    credentials: &Credentials,
    cursor: Option<&str>,
) -> Result<DeliveryPage> {
    let mut query = vec![("per_page", "100")];
    if let Some(cursor) = cursor {
        query.push(("cursor", cursor));
    }
    let response = send(
        app_request(api, credentials, Method::GET, "/app/hook/deliveries")
            .await?
            .query(query),
    )
    .await?;
    if !response.successful() {
        return Err(GitHubError::Unavailable);
    }
    let next_cursor = response.headers().get_all(LINK).iter().find_map(|value| {
        value.to_str().ok()?.split(',').find_map(|link| {
            let (url, params) = link.trim().split_once('>')?;
            if !params
                .split(';')
                .any(|param| param.trim() == "rel=\"next\"")
            {
                return None;
            }
            Url::parse(url.strip_prefix('<')?)
                .ok()?
                .query_pairs()
                .find_map(|(key, value)| (key == "cursor").then(|| value.into_owned()))
        })
    });
    let deliveries = response.json().map_err(|_| GitHubError::Unavailable)?;
    Ok(DeliveryPage {
        deliveries,
        next_cursor,
    })
}

/// One delivery as `GET /app/hook/deliveries/{delivery_id}` reports it, cut down to the allowlisted facts: which
/// delivery, for which installation and repository, the event name, when GitHub delivered it and its status. The
/// request and response (headers, signature and payload) are never decoded.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct DeliveryDetail {
    pub id: u64,
    pub guid: String,
    pub event: String,
    pub delivered_at: DateTime<Utc>,
    pub status: String,
    #[serde(default)]
    pub installation_id: Option<i64>,
    #[serde(default)]
    pub repository_id: Option<i64>,
}

/// Reads one delivery's detail with the App JWT. Only [`DeliveryDetail`]'s fields are kept.
pub async fn hook_delivery(
    api: &str,
    credentials: &Credentials,
    delivery_id: u64,
) -> Result<DeliveryDetail> {
    let response = send(
        app_request(
            api,
            credentials,
            Method::GET,
            &format!("/app/hook/deliveries/{delivery_id}"),
        )
        .await?,
    )
    .await?;
    if !response.successful() {
        return Err(GitHubError::Unavailable);
    }
    let detail: DeliveryDetail = response.json().map_err(|_| GitHubError::Unavailable)?;
    if detail.id != delivery_id {
        return Err(GitHubError::Unavailable);
    }
    Ok(detail)
}

/// Queues a redelivery of an existing attempt. GitHub sends the webhook asynchronously.
pub async fn redeliver_hook_delivery(
    api: &str,
    credentials: &Credentials,
    delivery_id: u64,
) -> Result<()> {
    let response = send(
        app_request(
            api,
            credentials,
            Method::POST,
            &format!("/app/hook/deliveries/{delivery_id}/attempts"),
        )
        .await?,
    )
    .await?;
    if response.status() == StatusCode::ACCEPTED {
        Ok(())
    } else {
        Err(GitHubError::Unavailable)
    }
}
