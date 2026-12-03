//! Transport for authenticated listener-to-worker credential admission.
use std::time::Duration;

use laravel::axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Deserialize, Serialize)]
pub struct Authorized<T> {
    pub actor_node_id: i64,
    pub key: String,
    pub fingerprint: Option<String>,
    pub command: T,
}

pub async fn send(path: &str, request: &Authorized<impl Serialize>) -> Option<(StatusCode, Value)> {
    let socket = std::env::var_os("ORBIT_RUST_ENGINE_SOCKET").filter(|p| !p.is_empty())?;
    let client = reqwest::Client::builder()
        .unix_socket(std::path::PathBuf::from(socket))
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .connect_timeout(Duration::from_secs(1))
        .timeout(Duration::from_secs(10))
        .build()
        .ok()?;
    let response = client
        .post(format!("http://127.0.0.1{path}"))
        .header("content-type", "application/json")
        .body(serde_json::to_vec(request).ok()?)
        .send()
        .await
        .ok()?;
    let status = response.status();
    let body = serde_json::from_slice(&response.bytes().await.ok()?).ok()?;
    Some((status, body))
}
