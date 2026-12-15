use axum::{Json, body::Bytes, extract::Path};
use laravel::container::Inject;
use orbit_extension::{Host, HostResult};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    invalid, storage,
    store::{self, Selection},
    sync,
};

type Reply = HostResult<Json<Value>>;

fn data(value: Value) -> Json<Value> {
    Json(Value::Object(
        [("data".into(), value)].into_iter().collect(),
    ))
}

// Never include serde diagnostics from a secret-bearing request in HTTP, MCP or Activity.
fn parse<T: serde::de::DeserializeOwned>(body: &[u8]) -> HostResult<T> {
    if body.iter().find(|b| !b.is_ascii_whitespace()) != Some(&b'{') {
        return Err(invalid());
    }
    serde_json::from_slice(body).map_err(|_| invalid())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    token: Option<String>,
    manage_firewalls: Option<bool>,
}

pub(super) async fn settings() -> Reply {
    Ok(data(store::settings().await.map_err(storage)?))
}

pub(super) async fn configure(body: Bytes) -> Reply {
    let Settings {
        token,
        manage_firewalls,
    } = parse(&body)?;
    if token.is_none() && manage_firewalls.is_none()
        || token.as_ref().is_some_and(|t| {
            t.is_empty() || t.len() > 4096 || !t.bytes().all(|b| b.is_ascii_graphic())
        })
    {
        return Err(invalid());
    }
    store::configure(token, manage_firewalls).await?;
    settings().await
}

pub(super) async fn show(Path(node): Path<String>) -> Reply {
    Ok(data(store::history(&node).await.map_err(storage)?))
}

pub(super) async fn preview(
    host: Inject<dyn Host>,
    Path(node): Path<String>,
    body: Bytes,
) -> Reply {
    let s = Selection {
        node,
        id: Uuid::new_v4().to_string(),
        profile: parse(&body)?,
        approvals: None,
        web_approval: crate::policy::WebApproval::Unrecorded,
    };
    Ok(data(sync::preview(&*host, &s).await?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Confirmation {
    preview_id: Uuid,
    #[serde(default)]
    pub adopt: bool,
}

pub(super) async fn select(host: Inject<dyn Host>, Path(node): Path<String>, body: Bytes) -> Reply {
    let confirmation: Confirmation = parse(&body)?;
    let (mut s, fingerprint) = store::pending(node, confirmation.preview_id.to_string()).await?;
    Ok(data(
        sync::select(&*host, &mut s, &fingerprint, &confirmation).await?,
    ))
}

pub(super) async fn deselect(Path(node): Path<String>) -> Reply {
    store::forget(&node).await?;
    Ok(data(json!({"node":node,"selected":false})))
}
